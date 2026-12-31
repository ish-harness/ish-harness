using System.Runtime.CompilerServices;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>Every object that serves host functions is collected when nobody closes it, and its functions are let go: an owned handle is
/// released and Rust's closed notice arrives; a run's functions end with the run.</summary>
public static class CollectedTests
{
    /// <summary>Makes the object, whose functions hold a marker, and keeps no reference to either.</summary>
    [MethodImpl(MethodImplOptions.NoInlining)]
    private static WeakReference Dropped(Action<object> open)
    {
        var marker = new object();
        open(marker);
        return new WeakReference(marker);
    }

    private static void Collected(string name, Action<object> open)
    {
        var marker = Dropped(open);
        for (var turn = 0; turn < 500 && marker.IsAlive; turn++)
        {
            GC.Collect();
            GC.WaitForPendingFinalizers();
            Thread.Sleep(20);
        }
        Check.That(!marker.IsAlive, $"{name} was never collected");
    }

    // A Graph keeps its node's function on the object; an Agent's functions serve the run that was given them.
    [Test]
    public static void AGraphWithANodeThatNobodyClosesIsCollected() => Collected("Graph", marker =>
        new Graph().AddNode("work", (_, _) => marker));

    private static Agent Holding(object marker) => new(
        tools: [new Tool("run", "Runs.", "text: string", (_, _) => marker)],
        modelHandler: (_, _) => new ModelResponse { Content = $"{marker.GetType().Name}" },
        onEvent: _ => GC.KeepAlive(marker));

    [Test]
    public static void TheFunctionsOfAnAgentAreLetGoWithTheAgent() => Collected("Agent", marker => Holding(marker).Run("x"));

    [Test]
    public static void AnAgentStreamThatNobodyClosesIsCollected() => Collected("AgentStream", marker => Holding(marker).Stream("x"));

    [Test]
    public static void AnAgentSessionThatNobodyClosesIsCollected() => Collected("AgentSession", marker => Holding(marker).StartSession());

    [Test]
    public static void AStoreWithAConnectorThatNobodyClosesIsCollected() => Collected("Persistence", marker =>
        _ = new Persistence(storage: _ => marker, storageClose: () => GC.KeepAlive(marker)));

    [Test]
    public static void ASandboxBackendThatNobodyClosesIsCollected() => Collected("SandboxBackend", marker =>
        _ = new SandboxBackend(
            execute: _ => throw new InvalidOperationException($"{marker}"),
            uploadFiles: _ => throw new InvalidOperationException($"{marker}"),
            downloadFiles: _ => throw new InvalidOperationException($"{marker}"),
            close: _ => GC.KeepAlive(marker)));

    [Test]
    public static void AFleetThatNobodyClosesIsCollected() => Collected("Fleet", marker =>
        _ = new Fleet([new Subagent("worker", "Works.", (_, _) => marker)]));

    [Test]
    public static void AnHttpServerThatNobodyClosesIsCollected() => Collected("HttpServer", marker =>
        _ = new HttpServer([new Tool("run", "Runs.", "text: string", (_, _) => marker)], port: 0));
}
