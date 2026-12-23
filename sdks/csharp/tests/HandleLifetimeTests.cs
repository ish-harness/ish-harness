using System.Net;
using System.Net.Sockets;
using System.Runtime.CompilerServices;
using System.Text;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>
/// An object the SDK no longer refers to is released to Rust when it is garbage collected (`handle.release`); Rust keeps it for as long as the core uses it.
/// The model is a loopback HTTP server (a session turn is served by Rust's own model): no provider is involved.
/// </summary>
public static class HandleLifetimeTests
{
    private static readonly Lazy<Dictionary<string, object?>> ModelConfig = new(() => StartModel(static () => { }).Config);

    /// <summary>Starts a loopback model server that streams a `done` reply to every request once `beforeReply` returns; stopping the listener ends it.</summary>
    private static (Dictionary<string, object?> Config, TcpListener Listener) StartModel(Action beforeReply)
    {
        var listener = new TcpListener(IPAddress.Loopback, 0);
        listener.Start();
        var text = "{\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"done\"}}]}";
        var end = "{\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}";
        var body = Encoding.UTF8.GetBytes($"data: {text}\n\ndata: {end}\n\ndata: [DONE]\n\n");
        var head = Encoding.ASCII.GetBytes($"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {body.Length}\r\nConnection: close\r\n\r\n");
        _ = Task.Run(async () =>
        {
            try
            {
                while (true)
                {
                    var client = await listener.AcceptTcpClientAsync();
                    _ = Task.Run(() => Serve(client, head, body, beforeReply));
                }
            }
            catch (Exception stopped) when (stopped is SocketException or ObjectDisposedException)
            {
                // the listener was stopped: the server is over
            }
        });
        var config = new Dictionary<string, object?>
        {
            ["provider"] = "openai_chat",
            ["name"] = "fixture",
            ["base_url"] = $"http://127.0.0.1:{((IPEndPoint)listener.LocalEndpoint).Port}/v1",
            ["api_key"] = "fixture",
            ["retry_attempts"] = 0,
        };
        return (config, listener);
    }

    private static void Serve(TcpClient client, byte[] head, byte[] body, Action beforeReply)
    {
        using (client)
        {
            try
            {
                var stream = client.GetStream();
                var received = new List<byte>();
                var one = new byte[1];
                while (!(received.Count >= 4 && received[^4] == '\r' && received[^3] == '\n' && received[^2] == '\r' && received[^1] == '\n'))
                {
                    if (stream.Read(one, 0, 1) == 0) return;
                    received.Add(one[0]);
                }
                var headers = Encoding.ASCII.GetString(received.ToArray());
                var marker = "content-length:";
                var at = headers.ToLowerInvariant().IndexOf(marker, StringComparison.Ordinal);
                var length = at < 0 ? 0 : int.Parse(headers[(at + marker.Length)..].Split('\r')[0].Trim());
                for (var read = 0; read < length;) read += stream.Read(new byte[Math.Min(8192, length - read)], 0, Math.Min(8192, length - read));
                beforeReply();
                stream.Write(head);
                stream.Write(body);
                stream.Flush();
            }
            catch (IOException)
            {
            }
        }
    }

    /// <summary>Runs the collector and fails unless every watched object was reclaimed: a lifetime test whose objects were never collected would prove nothing.</summary>
    internal static void RequireCollected(List<WeakReference> watched)
    {
        for (var round = 0; round < 10 && watched.Any(reference => reference.IsAlive); round++) CollectEverything();
        Check.That(watched.All(reference => !reference.IsAlive), "an object the test made unreachable was not collected: the test would prove nothing");
    }

    private static void CollectEverything()
    {
        for (var i = 0; i < 5; i++)
        {
            GC.Collect(GC.MaxGeneration, GCCollectionMode.Forced, true);
            GC.WaitForPendingFinalizers();
            Thread.Sleep(20);
        }
    }

    /// <summary>Whether Rust still has the context behind `handle` (asked by the handle id, past the SDK object).</summary>
    private static bool CoreContextIsOpen(string handle)
    {
        try
        {
            Core.Call<object>("context.get", new Dictionary<string, object?> { ["handle"] = handle, ["key"] = "k" });
        }
        catch (IshException error)
        {
            Check.That(error.Message.Contains("Invalid context handle"), error.Message);
            return false;
        }
        return true;
    }

    private static string Drain(AgentStream stream)
    {
        var events = 0;
        foreach (var _ in stream) events++;
        Check.That(events > 0, "the stream delivered its events");
        return stream.Result().Content!;
    }

    [MethodImpl(MethodImplOptions.NoInlining)]
    private static (AgentSession Session, string Handle) SessionOfTemporaryAgent(List<WeakReference> watched)
    {
        var context = new Context();
        var agent = new Agent(context: context, modelConfig: ModelConfig.Value);
        watched.Add(new WeakReference(context));
        watched.Add(new WeakReference(agent));
        return (agent.StartSession(), context.Handle());
    }

    [Test]
    public static void ASessionPromptedAfterItsAgentAndContextAreUnreachableStillWorks()
    {
        var watched = new List<WeakReference>();
        var (session, handle) = SessionOfTemporaryAgent(watched); // the agent and the context are unreachable now: only Rust's session refers to the context
        RequireCollected(watched);
        Check.That(CoreContextIsOpen(handle), "the session still uses the context: Rust kept it past the release");
        for (var turn = 0; turn < 2; turn++)
        {
            var stream = session.Prompt("x");
            CollectEverything();
            Check.Equal("done", Drain(stream), "the turn's answer");
            Check.That(CoreContextIsOpen(handle), "the context is open after the turn");
        }
        session.Dispose();
        CollectEverything();
        Check.That(!CoreContextIsOpen(handle), "the last user of the released handle ended: Rust closed it");
    }

    [MethodImpl(MethodImplOptions.NoInlining)]
    private static AgentStream StreamOfTemporaryAgent(List<WeakReference> watched)
    {
        var context = new Context();
        var agent = new Agent(context: context, modelHandler: (_, _) => new ModelResponse { Content = "done" });
        watched.Add(new WeakReference(context));
        watched.Add(new WeakReference(agent));
        return agent.Stream("x");
    }

    [Test]
    public static void AStreamOfADroppedAgentIsConsumedLater()
    {
        var watched = new List<WeakReference>();
        var stream = StreamOfTemporaryAgent(watched); // the agent and the context it borrows are unreachable now
        RequireCollected(watched);
        Check.Equal("done", Drain(stream), "the stream's result");
        stream.Dispose();
    }

    [MethodImpl(MethodImplOptions.NoInlining)]
    private static EvalRun RunOfTemporaryPersistence(List<WeakReference> watched)
    {
        var persistence = new Persistence();
        watched.Add(new WeakReference(persistence));
        return Evaluation.PrepareRun(new[] { new EvalCase { Id = "sum", Input = "2+2", ExpectedOutputContains = "4" } }, persistence: persistence, runId: "run-1");
    }

    [Test]
    public static void AnEvalRunWorksAfterItsPersistenceIsUnreachable()
    {
        var watched = new List<WeakReference>();
        using var run = RunOfTemporaryPersistence(watched);
        RequireCollected(watched);
        Check.That(run.Finish(status: TerminalStatus.Failed).Released == true, "releasing the claim goes through the persistence handle");
    }

    [Test]
    public static void AReleasedRunClaimLetsTheRunIdBePreparedAgain()
    {
        using var persistence = new Persistence();
        EvalRun Prepare() => Evaluation.PrepareRun(new[] { new EvalCase { Id = "a", Input = "x" } }, persistence: persistence, runId: "run-1");
        using var abandoned = Prepare();
        var refused = false;
        try
        {
            Prepare().Dispose();
        }
        catch (IshException)
        {
            refused = true;
        }
        Check.That(refused, "a claimed run is not prepared a second time");
        var released = Evaluation.ReleaseRunClaim("run-1", persistence: persistence);
        Check.That(released.Released && released.RunId == "run-1", "the claim is released");
        Check.That(!Evaluation.ReleaseRunClaim("run-1", persistence: persistence).Released, "nothing is claimed any more");
        Prepare().Dispose();
    }

    [Test]
    public static void ClosingAContextASessionUsesTakesEffectAtOnce()
    {
        var context = new Context();
        var handle = context.Handle();
        using var session = new Agent(context: context, modelConfig: ModelConfig.Value).StartSession();
        Check.That(CoreContextIsOpen(handle), "the context is open while the session uses it");
        context.Dispose();
        Check.That(!CoreContextIsOpen(handle), "an explicit close is handle.close: at once");
        var error = Check.Throws<HandleClosedError>(() => context.Get("k"), "a later use of the closed context");
        Check.Equal("handle_closed", error.Code, "code");
    }

    /// <summary>Whether Rust still serves the session behind `handle` (asked by the handle id, past the SDK object).</summary>
    private static bool SessionIsOpen(string handle)
    {
        try
        {
            Core.Call<object>("session.config", new Dictionary<string, object?> { ["handle"] = handle });
        }
        catch (IshException)
        {
            return false;
        }
        return true;
    }

    private static void WaitSessionClosed(string handle)
    {
        var deadline = DateTime.UtcNow.AddSeconds(15);
        while (SessionIsOpen(handle))
        {
            Check.That(DateTime.UtcNow < deadline, "the released session never closed");
            CollectEverything();
        }
    }

    [MethodImpl(MethodImplOptions.NoInlining)]
    private static (AgentStream Stream, string Handle) PromptOfTemporarySession(List<WeakReference> watched, Dictionary<string, object?> model)
    {
        var session = new Agent(modelConfig: model).StartSession();
        watched.Add(new WeakReference(session));
        return (session.Prompt("x"), session.Handle());
    }

    /// <summary>
    /// A session released by its handle (its object was collected) stays alive until its running turn's prompt stream is read to the end, closed
    /// or released. The model holds its reply, so the turn is still running when the session is collected: Rust still has the session then, the
    /// stream is read to its end once the reply is let go, and the session closes when the stream is closed.
    /// </summary>
    [Test]
    public static void ASessionsPromptStreamIsReadToTheEndAfterTheSessionIsUnreachable()
    {
        using var asked = new ManualResetEventSlim();
        using var release = new ManualResetEventSlim();
        var (model, listener) = StartModel(() =>
        {
            asked.Set();
            release.Wait(TimeSpan.FromSeconds(60));
        });
        try
        {
            var watched = new List<WeakReference>();
            var (stream, handle) = PromptOfTemporarySession(watched, model); // the session is unreachable now: only its running turn keeps it open
            Check.That(asked.Wait(TimeSpan.FromSeconds(20)), "the turn never reached the model");
            RequireCollected(watched);
            Check.That(SessionIsOpen(handle), "the session closed under its running turn");
            release.Set();
            Check.Equal("done", Drain(stream), "the turn's result");
            stream.Dispose();
            WaitSessionClosed(handle);
        }
        finally
        {
            release.Set();
            listener.Stop();
        }
    }

    [MethodImpl(MethodImplOptions.NoInlining)]
    private static (SessionEventStream Log, string Handle) LogOfTemporarySession(List<WeakReference> watched)
    {
        var session = new Agent(modelConfig: ModelConfig.Value).StartSession();
        watched.Add(new WeakReference(session));
        using (var turn = session.Prompt("x")) Drain(turn);
        return (session.Events(afterSequence: 0), session.Handle());
    }

    [Test]
    public static void ASessionsEventStreamIsReadAfterTheSessionIsUnreachable()
    {
        var watched = new List<WeakReference>();
        var (log, handle) = LogOfTemporarySession(watched); // the session is unreachable now: only its log keeps it open
        RequireCollected(watched);
        var kinds = new List<CoreEventKind>();
        foreach (var item in log)
        {
            kinds.Add(item.Kind);
            Check.That(SessionIsOpen(handle), "the session closed while its log was read");
            if (item.Kind == CoreEventKind.TurnEnd) break; // leaving the loop closes the log
        }
        Check.That(kinds.Count >= 3 && kinds[0] == CoreEventKind.SandboxState && kinds[1] == CoreEventKind.TurnStart && kinds[^1] == CoreEventKind.TurnEnd, "the log of the collected session");
        WaitSessionClosed(handle);
    }

    [MethodImpl(MethodImplOptions.NoInlining)]
    private static void DropAStreamUnread(Cancellation shared)
    {
        // A cancellable host token is what makes the stream own a token of its own, linked to the caller's Cancellation.
        using var host = new CancellationTokenSource();
        new Agent(modelConfig: ModelConfig.Value).StreamAsync("x", shared, cancellationToken: host.Token).GetAwaiter().GetResult();
    }

    [Test]
    public static void ADroppedStreamLeavesNothingInTheCallersCancellation()
    {
        var shared = new Cancellation();
        var callbacks = typeof(Cancellation).GetField("_callbacks", System.Reflection.BindingFlags.NonPublic | System.Reflection.BindingFlags.Instance)!;
        int Linked() => ((System.Collections.ICollection)callbacks.GetValue(shared)!).Count;
        for (var i = 0; i < 4; i++) DropAStreamUnread(shared);
        var clock = System.Diagnostics.Stopwatch.StartNew();
        while (Linked() > 0 && clock.Elapsed < TimeSpan.FromSeconds(20)) CollectEverything();
        Check.That(Linked() == 0, $"{Linked()} dropped streams are still linked");
    }
}
