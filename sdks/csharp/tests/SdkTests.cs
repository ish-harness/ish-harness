using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>Behaviour of the generated C# SDK against the in-process core (the same facts as crates/ish-harness/tests/sdk.rs).</summary>
public static class SdkTests
{
    [Test]
    public static void ABadMemberOfAnOpenAnswerIsDecodeFailedWhenItIsReadAndTheObjectCloses()
    {
        var handle = Core.Call<JsonElement>("cycle_detector.create", new { }).GetProperty("handle").GetString()!;
        var cell = new HandleCell(handle, true, "Fleet", new { warnings = 5 });
        var error = Check.Throws<IshException>(() => cell.Member<IReadOnlyList<Warning>?>("warnings"), "a bad member");
        Check.Equal("decode_failed", error.Code, "code");
        cell.Close();
    }

    [Test]
    public static void AnAsyncLambdaOnACallbackThatReturnsNothingIsRefused()
    {
        var calls = new int[1];
        var error = Check.Throws<IshException>(() => new Agent(modelHandler: HostModel(calls)).Run("hello", onEvent: async _ => await Task.Yield()), "async void event handler");
        Check.That(error.Code == "invalid_argument" && error.Message.Contains("await foreach"), error.Message);
        Action callback = async () => await Task.Yield();
        var listener = Check.Throws<IshException>(() => new Cancellation().OnCancel(callback), "async void cancel callback");
        Check.That(listener.Message.Contains("not async"), listener.Message);
        Check.Equal(0, calls[0], "the model was not called");
    }

    [Test]
    public static void AnUnencodableAgentRequestNeverCallsTheModel()
    {
        var calls = new int[1];
        Check.Throws<Exception>(() => new Agent(modelHandler: HostModel(calls)).Run("hello", modelConfig: (Action)(() => { })), "unencodable request");
        Check.Equal(0, calls[0], "the model was not called");
    }

    private static T Host<T>(string json) => JsonSerializer.Deserialize<T>(json)!;

    private static Func<HostModelRequest, ModelChunks, ModelResponse> HostModel(int[] calls) => (request, _) =>
    {
        var n = calls[0]++;
        var sawToolResult = (request.Messages ?? []).Any(m => m.Role == "tool");
        if (n == 0 && !sawToolResult)
        {
            return new ModelResponse { ToolCalls = [Host<ToolCall>("""{"id":"call_1","name":"echo","arguments":{"text":"hi"}}""")] };
        }
        return new ModelResponse { Content = "done" };
    };

    private static Tool Echo(Func<JsonObject, Cancellation, object> run) => new("echo", "Echo", "text: string", run);

    [Test]
    public static void AnOperationReturnsItsBareResponse()
    {
        Check.That(Security.CheckDomain("https://example.com/page", ["example.com"]), "an allowed domain");
        Check.That(!Security.CheckDomain("https://evil.test/page", ["example.com"]), "a domain that is not allowed");
    }

    [Test]
    public static void ABlockingAndAnAsyncFormAgree()
    {
        var blocking = Security.Sanitize("key sk-live-1234567890abcdef", maskSecrets: true);
        var asynchronous = Security.SanitizeAsync("key sk-live-1234567890abcdef", maskSecrets: true).GetAwaiter().GetResult();
        Check.Equal(blocking, asynchronous, "async form");
    }

    /// <summary>2^53 + 1 has no exact double: it goes to Rust in a request and comes back in its answer as the same integer.</summary>
    [Test]
    public static void AnIntegerAbove2To53RoundTripsExactly()
    {
        using var context = new Context();
        context.Set("n", 9007199254740993L);
        Check.Equal("9007199254740993", context.Get("n")!.Value.ToString(), "the integer read back");
    }

    [System.Runtime.CompilerServices.MethodImpl(System.Runtime.CompilerServices.MethodImplOptions.NoInlining)]
    private static string ClosedContext(List<WeakReference> watched)
    {
        var first = new Context();
        var handle = first.Handle();
        first.Close();
        Check.Equal("handle_closed", Check.Throws<IshException>(() => first.Get("k"), "a closed context").Code, "the closed context's error");
        watched.Add(new WeakReference(first));
        return handle;
    }

    /// <summary>A release of a closed handle (the finalizer of an object closed before) answers closed=false, every time, and touches no other
    /// handle; the closed object stays closed.</summary>
    [Test]
    public static void ReleasingAHandleAfterItsCloseIsHarmless()
    {
        var watched = new List<WeakReference>();
        var handle = ClosedContext(watched);
        using var second = new Context();
        second.Set("k", 1);
        bool Release() => Core.Call<HandleReleaseResponse>("handle.release", new Dictionary<string, object?> { ["handle"] = handle }).Closed;
        Check.That(!Release() && !Release(), "a release of the closed handle answered closed");
        for (var i = 0; i < 5 && watched.Any(reference => reference.IsAlive); i++)
        {
            GC.Collect(GC.MaxGeneration, GCCollectionMode.Forced, true);
            GC.WaitForPendingFinalizers();
        }
        Check.That(watched.All(reference => !reference.IsAlive), "the closed context was not collected: the test would prove nothing");
        Check.Equal("1", second.Get("k")!.Value.ToString(), "the other context's value");
        Check.That(!Release(), "a release of the closed handle answered closed");
    }

    [Test]
    public static void ACancellationReachesAHostToolAndTheRunReturnsCancelled()
    {
        var cancel = new Cancellation();
        var saw = new ManualResetEventSlim();
        var agent = new Agent(
            tools: [Echo((arguments, handlerCancel) =>
            {
                _ = Task.Delay(50).ContinueWith(_ => cancel.Cancel());
                for (var i = 0; i < 1000 && !handlerCancel.IsCancelled(); i++) Thread.Sleep(10);
                if (handlerCancel.IsCancelled()) saw.Set();
                return "stopped";
            })],
            modelHandler: HostModel([0]));
        var response = agent.Run("x", cancellation: cancel);
        Check.That(saw.Wait(TimeSpan.FromSeconds(5)), "the host tool saw the cancellation");
        Check.Equal("cancelled", response.StopReason.Value, "a cancelled run returns a result with stop_reason cancelled");
    }

    [Test]
    public static void ARequestRustRefusesFailsWithInvalidArgument()
    {
        var error = Check.Throws<InvalidArgumentError>(() => new Agent(modelHandler: HostModel([1])).Run("x", timeout: double.NaN), "non-finite number");
        Check.Equal("invalid_argument", error.Code, "code");
    }

    [Test]
    public static void AMemberRustSentAsNullIsWrittenBackAsNullAndAnAbsentOneStaysAbsent()
    {
        var decoded = Codec.Decode<MailboxMessage>(Codec.Parse("{\"seq\":1,\"topic\":null}"));
        var written = Codec.Encode(decoded);
        Check.That(written.Contains("\"topic\":null", StringComparison.Ordinal), "an explicit null is written back as null: " + written);
        Check.That(!written.Contains("payload", StringComparison.Ordinal), "an absent member stays absent: " + written);
        var built = new MailboxMessage { Seq = 1 };
        Check.That(!Codec.Encode(built).Contains("topic", StringComparison.Ordinal), "a host-built unset member is omitted");
        decoded.Topic = "jobs";
        Check.That(Codec.Encode(decoded).Contains("\"topic\":\"jobs\"", StringComparison.Ordinal), "a set member is written as its value");
    }

    [Test]
    public static void AGraphRunsItsHostNodesInOrder()
    {
        var graph = new Graph(entry: "plan");
        var seen = new List<string>();
        graph.AddNode("plan", (args, cancel) => { lock (seen) seen.Add("plan"); return new { step = "planned" }; });
        graph.AddNode("act", (args, cancel) => { lock (seen) seen.Add("act"); return new { step = "acted" }; });
        graph.AddEdge("plan", "act");
        graph.AddEdge("act", "END");
        var run = new Workflow("graph-1").RunGraph(graph, new { city = "Oslo" });
        Check.Equal("completed", run.Status.ToString(), "run status");
        Check.Equal("plan,act", string.Join(",", seen), "node order");
    }

    [Test]
    public static void AGraphNodeHandlerIsServedByNameAndAsync()
    {
        var graph = new Graph(entry: "only");
        graph.AddNode("only", (args, cancel) => new { ok = true });
        graph.AddEdge("only", "END");
        var run = new Workflow("graph-2").RunGraphAsync(graph, new { }).GetAwaiter().GetResult();
        Check.Equal("completed", run.Status.ToString(), "async run status");
    }

    [Test]
    public static void AnObjectOwnsItsHandleAndCloseIsIdempotent()
    {
        var pad = new Scratchpad();
        pad.Set("draft", "v1");
        Check.Equal("v1", pad.Get("draft").Value?.ToString(), "the value written");
        pad.Close();
        pad.Close();
        var error = Check.Throws<HandleClosedError>(() => pad.Get("draft"), "closed object");
        Check.Equal("handle_closed", error.Code, "code");
    }

    [Test]
    public static void ClosingBeforeTheFirstUseMarksTheObjectClosed()
    {
        var pad = new Scratchpad();
        pad.Close();
        pad.Close();
        var error = Check.Throws<HandleClosedError>(() => pad.Get("draft"), "object closed before its first use");
        Check.Equal("handle_closed", error.Code, "code");
    }

    [Test]
    public static void ACancelledPollEndsWithStreamCancelled()
    {
        using var bus = new EventBus();
        var subscription = bus.Subscribe("*")!;
        var cancellation = new Cancellation();
        _ = Task.Run(() =>
        {
            Thread.Sleep(100);
            cancellation.Cancel();
        });
        var error = Check.Throws<CancelledError>(() => bus.Poll(subscription, cancellation: cancellation, waitMs: 10_000), "cancelled poll");
        Check.Equal("stream_cancelled", error.Code, "code");
    }

    [Test]
    public static void AnOpenEnumCarriesAnyStringAndRustValidatesIt()
    {
        ProviderKind known = "openai_chat";
        Check.Equal("openai_chat", known.Value, "implicit conversion");
        Check.That(known == new ProviderKind("openai_chat"), "value equality");
        var agent = new Agent(modelConfig: new ModelConfig { Provider = "no_such_provider", Name = "m" });
        var error = Check.Throws<IshException>(() => agent.Run("x"), "unknown provider");
        Check.That(error.Message.Length > 0, "Rust names the problem");
    }

    [Test]
    public static void AnAgentRunServesHostToolsAndAHostModel()
    {
        var seen = new List<JsonObject>();
        var agent = new Agent(tools: [Echo((arguments, _) =>
        {
            lock (seen) seen.Add(arguments);
            return "echoed";
        })], modelHandler: HostModel([0]));
        var response = agent.Run("say hi");
        Check.Equal("done", response.Content, "content");
        Check.Equal(1L, response.ToolCallsCount, "tool calls");
        Check.Equal(1, seen.Count, "the host tool ran once");
        Check.Equal("hi", seen[0]["text"]!.GetValue<string>(), "the tool's arguments");
    }

    [Test]
    public static void AnAsyncAgentRunAcceptsAsynchronousTools()
    {
        var page = new AsyncTool("echo", "Echo", "text: string", async (_, _) =>
        {
            await Task.Delay(5);
            return "echoed";
        });
        Check.That(page.IsAsync, "an AsyncTool is asynchronous");
        var response = new Agent(tools: [page], modelHandler: HostModel([0])).RunAsync("x").GetAwaiter().GetResult();
        Check.Equal("done", response.Content, "content");
        Check.Equal(1L, response.ToolCallsCount, "tool calls");
    }

    [Test]
    public static void AFailingHostToolReportsItsOwnMessage()
    {
        var agent = new Agent(tools: [Echo((_, _) => throw new InvalidOperationException("boom"))], modelHandler: HostModel([0]), toolErrors: "raise");
        var error = Check.Throws<HostCallbackFailedError>(() => agent.Run("x"), "failing tool");
        Check.Equal("host_callback_failed", error.Code, "code");
        Check.That(error.Message.Contains("boom"), error.Message);
    }

    [Test]
    public static void AnAgentStreamIteratesEventsAndReturnsTheResult()
    {
        using var stream = new Agent(modelHandler: HostModel([1])).Stream("x");
        var events = stream.ToList();
        Check.That(events.Count > 0, "events");
        Check.That(stream.Next() is null && stream.Next() is null, "Rust answers after the end");
        Check.Equal("done", stream.Result().Content, "result");
        stream.Close();
        stream.Close();
    }

    [Test]
    public static async Task AnAgentStreamIteratesAsynchronously()
    {
        await using var stream = await new Agent(modelHandler: HostModel([1])).StreamAsync("x");
        var count = 0;
        await foreach (var _ in stream) count++;
        Check.That(count > 0, "events");
        Check.Equal("done", (await stream.ResultAsync()).Content, "result");
    }

    [Test]
    public static void AnAgentStreamPreservesHostCallbackCauseOnResult()
    {
        var cause = new InvalidOperationException("stream host boom");
        var agent = new Agent(modelHandler: (_, _) => throw cause);

        IshException Drain(AgentStream stream)
        {
            try
            {
                while (stream.Next() is not null) { }
                stream.Result();
                throw new InvalidOperationException("expected IshException");
            }
            catch (IshException error)
            {
                return error;
            }
        }

        async Task<IshException> DrainAsync(AgentStream stream)
        {
            try
            {
                while (await stream.NextAsync() is not null) { }
                await stream.ResultAsync();
                throw new InvalidOperationException("expected IshException");
            }
            catch (IshException error)
            {
                return error;
            }
        }

        using var streamSync = agent.Stream("x");
        Check.That(ReferenceEquals(cause, Drain(streamSync).InnerException), "sync stream preserves host callback cause");
        using var streamAsync = agent.StreamAsync("x").GetAwaiter().GetResult();
        Check.That(ReferenceEquals(cause, DrainAsync(streamAsync).GetAwaiter().GetResult().InnerException), "async stream preserves host callback cause");
    }

    [Test]
    public static void ANonStringOpenEnumFailsWithDecodeFailed()
    {
        var err = Check.Throws<CodecError>(() => JsonSerializer.Deserialize<ProviderKind>("123"), "non-string open enum");
        Check.Equal("decode_failed", err.Code, "code");
    }

    [Test]
    public static void AnUnknownNativeErrorCodeIsUnclassified()
    {
        var unknown = Check.Throws<IshException>(() => Ish.Harness.Runtime.OpenEnvelope("""{"ok":false,"error":"x","code":"not_in_the_catalogue"}"""), "unknown code");
        Check.That(unknown.Code == "unclassified_error" && unknown.Message == "x", "normalized error");
    }

    [Test]
    public static void AMemberTheSdkFillsIsOnTheWireButInNoPrintedOrSerialisedForm()
    {
        var response = Codec.Decode<Ish.Harness.Types.A2aCreateResponse>(Codec.Parse("""{"handle":"hsecret"}"""));
        Check.That(!response.ToString().Contains("hsecret"), "not in ToString");
        Check.That(!System.Text.Json.JsonSerializer.Serialize(response).Contains("hsecret"), "not in a caller's serialisation");
        Check.That(Codec.Encode(response).Contains("hsecret"), "still in what the SDK sends");
        var fleet = Codec.Decode<Ish.Harness.Types.AsyncJobsOpenFleetResponse>(Codec.Parse("""{"handle":"fleet1","store_handle":"store1"}"""));
        Check.That(fleet.Handle == "fleet1" && fleet.StoreHandle == "store1", "every filled member of a type is read, not only the first");
    }

    [Test]
    public static void AnAnswersUnknownMemberIsKeptButNotShown()
    {
        var response = Codec.Decode<Ish.Harness.Types.A2aMessageRouteResponse>(Codec.Parse("""{"error":"x","future_member":"kept-value"}"""));
        Check.That(!response.ToString().Contains("kept-value"), "not in ToString");
        Check.That(Codec.Encode(response).Contains("kept-value"), "round-trips through the SDK's codec");
    }

    [Test]
    public static void ARequestsExtraIsSentAsTheExtraMemberAndRustRefusesACollision()
    {
        var step = new Ish.Harness.Types.PlanStepUpdate { Id = "s1", Title = "t", Extra = new() { ["caller_member"] = Codec.Parse("2") } };
        Check.That(Codec.Encode(step).Contains("\"extra\":{\"caller_member\":2}"), "extra is one member, exactly as given");
        using var plan = new Plan();
        plan.UpdateSteps(new[] { step });
        var error = Check.Throws<InvalidArgumentError>(() => plan.UpdateSteps(new[] { step with { Extra = new() { ["title"] = Codec.Parse("2") } } }), "collision");
        Check.That(error.Message.Contains("title"), "Rust names the key");
    }

    [Test]
    public static void AHostErrorIsBuiltByRustWithTheCataloguesMessage()
    {
        var error = HostErrors.Make("state_unexpected", null, ("subject", "the stream"), ("state", "closed"));
        Check.Equal("state_unexpected", error.Code, "the catalogue's code");
        Check.That(error.Message.Contains("the stream") && error.Message.Contains("closed"), "Rust filled the template: " + error.Message);
    }

    [Test]
    public static void AHandleMemberOfARequestIsTheObjectOnTheCallerSideAndItsIdOnTheWire()
    {
        using var persistence = new Persistence();
        var request = new Ish.Harness.Types.ContextCreateRequest { Persistence = persistence };
        Check.That(Codec.Encode(request).Contains("\"persistence_handle\":\"" + persistence.Handle() + "\""), "the wire carries the handle id");
    }

    [Test]
    public static void ATypedErrorTakesItsDetails()
    {
        var err = new ApprovalRequiredError("msg", new ApprovalRequiredDetails());
        Check.Equal("approval_required", err.Code, "the class's own code");
        Check.Equal("msg", err.Message, "message");
    }

    [Test]
    public static void AToolThatRequiresApprovalRaisesApprovalRequired()
    {
        var delete = new Tool("delete_files", "Delete files.", "path: string", (_, _) => "deleted", requiresApproval: true);
        var model = (HostModelRequest request, ModelChunks _) => (request.Messages ?? []).Any(m => m.Role == "tool")
            ? new ModelResponse { Content = "done" }
            : new ModelResponse { ToolCalls = [Host<ToolCall>("""{"id":"call_1","name":"delete_files","arguments":{"path":"/tmp/demo"}}""")] };
        var error = Check.Throws<ApprovalRequiredError>(() => new Agent(tools: [delete], modelHandler: model).Run("Delete the files."), "approval");
        Check.That(error.Details?.Reason is not null, "the reason is typed");
    }

    [Test]
    public static void ANestedValueIsBuiltWithTargetTypedNew()
    {
        using var plan = new Plan();
        plan.UpdateSteps([new() { Title = "outline", Status = "in_progress" }, new() { Title = "write", Status = "pending" }]);
        Check.Equal(2, plan.Steps().Count, "steps");
    }

    [Test]
    public static void BytesAreByteArrays()
    {
        using var blobs = new BlobTable();
        var reference = blobs.Store("", data: [1, 2, 3, 255]).Reference;
        Check.That(blobs.Get(reference!).Data!.SequenceEqual(new byte[] { 1, 2, 3, 255 }), "the bytes round-trip as byte[]");
    }

    [Test]
    public static void NulInLoadedNativeArgumentUsesCatalogueError()
    {
        Ish.Harness.Native.Library.Load();
        var error = Check.Throws<IshException>(() => Ish.Harness.Runtime.NativeCall("bad\0name", "{}"), "NUL");
        Check.Equal("nul_byte", error.Code, "code");
        Check.Equal(Ish.Harness.Errors.HostErrors.Make("nul_byte", null).Message, error.Message, "message");
    }
}
