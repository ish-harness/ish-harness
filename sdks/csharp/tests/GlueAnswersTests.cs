using System.Text.Json;
using Ish.Harness.Errors;
using Ish.Harness.Native;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>What a caller sees is what Rust answered: the glue corrects no value, replaces no error and keeps no answer.</summary>
public static class GlueAnswersTests
{
    [Test]
    public static void ALoneSurrogateInAPlainTextMemberReachesRustAsItIs()
    {
        var error = Check.Throws<InvalidArgumentError>(() => new AgentsMd(path: "\uD800"), "Rust refuses the surrogate; no file named U+FFFD is read");
        Check.That(error.Message.Contains("lone surrogate"), error.Message);
    }

    [Test]
    public static void AClosedHandleInARequestIsRustsOwnError()
    {
        var persistence = new Persistence();
        persistence.Close();
        var error = Check.Throws<HandleClosedError>(() => Codec.Encode(new EvalRunListRequest { Persistence = persistence }), "a closed handle");
        Check.Equal("handle_closed", error.Code, "the code of a closed handle");
    }

    [Test]
    public static void AnExplicitNullInAStructThatIsAMapValueIsSentAgain()
    {
        var graph = Codec.Decode<WorkflowGraph>(Codec.Parse("{\"entry\":\"a\",\"conditional_edges\":{\"a\":{\"branches\":[],\"default\":null}}}"));
        using var sent = JsonDocument.Parse(Codec.Encode(graph));
        var edges = sent.RootElement.GetProperty("conditional_edges").GetProperty("a");
        Check.That(edges.TryGetProperty("default", out var kept) && kept.ValueKind == JsonValueKind.Null, $"the null is gone: {edges}");
    }

    [Test]
    public static void TheDetailsOfAnErrorFromRustAreReadAfreshEachTime()
    {
        var sent = new Dictionary<string, JsonElement> { ["kind"] = Codec.Parse("\"tool\""), ["reason"] = Codec.Parse("\"r\"") };
        var error = (ApprovalRequiredError)ErrorTable.Create("approval_required", "approve", sent, null); // one that came from Rust
        error.Details!.Reason = "set by the caller";
        Check.Equal("r", error.Details!.Reason, "what a caller sets on one answer is not in the next");
    }

    [Test]
    public static void ExplicitNullsInAListOfMapsAndInAMapOfListsAreSentAgain()
    {
        const string graph = "{\"entry\":\"a\",\"conditional_edges\":{\"a\":{\"branches\":[],\"default\":null}}}";
        var inList = Codec.Decode<List<Dictionary<string, WorkflowGraph>>>(Codec.Parse($"[{{\"one\":{graph}}}]"));
        var inMap = Codec.Decode<Dictionary<string, List<WorkflowGraph>>>(Codec.Parse($"{{\"one\":[{graph}]}}"));
        using var list = JsonDocument.Parse(Codec.Encode(inList));
        using var map = JsonDocument.Parse(Codec.Encode(inMap));
        foreach (var sent in new[] { list.RootElement[0].GetProperty("one"), map.RootElement.GetProperty("one")[0] })
        {
            var edges = sent.GetProperty("conditional_edges").GetProperty("a");
            Check.That(edges.TryGetProperty("default", out var kept) && kept.ValueKind == JsonValueKind.Null, $"the null is gone: {edges}");
        }
    }

    /// <summary>A blocking call whose tool answered a task and was refused: the request's own token id and the thread that serves it.</summary>
    private static (ulong Token, Thread Serving, Action End) Refused()
    {
        var later = new TaskCompletionSource<object>(TaskCreationOptions.RunContinuationsAsynchronously);
        var told = new ManualResetEventSlim();
        Cancellation? kept = null;
        Thread? serving = null;
        var tool = new Tool("echo", "Echo", "", (System.Text.Json.Nodes.JsonObject _, Cancellation cancel) =>
        {
            kept = cancel;
            serving = Thread.CurrentThread;
            cancel.OnCancel(told.Set);
            return (object)later.Task;
        });
        var agent = new Agent(tools: [tool], toolErrors: "raise", modelHandler: (HostModelRequest _, ModelChunks _) =>
            new ModelResponse { ToolCalls = [JsonSerializer.Deserialize<ToolCall>("""{"id":"call_1","name":"echo","arguments":{}}""")!] });
        var error = Check.Throws<AsyncHandlerInSyncCallError>(() => agent.Run("x"), "a blocking call");
        Check.Equal("async_handler_in_sync_call", error.Code, "Rust's code");
        Check.That(told.Wait(TimeSpan.FromSeconds(10)) && kept!.IsCancelled(), "the work is told that its request is over");
        return (kept!.Token, serving!, () =>
        {
            later.SetResult("late");
            Check.That(serving!.Join(TimeSpan.FromSeconds(10)), "the request ended with the work");
            GC.KeepAlive(kept);
        });
    }

    /// <summary>Releasing a token id answers 0 when the id was still held and 1 when it was released already: asked of this request's own id.</summary>
    [Test]
    public static void AToolThatAnswersATaskInABlockingCallIsRefusedAndKeepsItsCancellationUntilItEnds()
    {
        var running = Refused();
        Check.That(running.Serving.IsAlive, "the request waits for the work");
        Check.Equal(0, Library.CancellationTokenRelease(running.Token), "the request's token is held while the work runs");
        running.End();
        var ended = Refused();
        ended.End();
        Check.Equal(1, Library.CancellationTokenRelease(ended.Token), "and released once it ended");
    }
}
