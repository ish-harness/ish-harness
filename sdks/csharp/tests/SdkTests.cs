using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>Behaviour of the generated C# SDK against the in-process core (the same facts as crates/ish-harness/tests/sdk.rs).</summary>
public static class SdkTests
{
    private static JsonElement Json(string text) => JsonDocument.Parse(text).RootElement.Clone();

    private static readonly CryptoSha256Request Abc = new() { Text = "abc" };

    [Test]
    public static void AnOperationReturnsItsTypedResponse()
    {
        using var client = IshClient.Open(new ClientOptions());
        Check.Equal("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", client.CryptoSha256(Abc).Sha256, "sha256 of abc");
    }

    [Test]
    public static void ABlockingAndAnAsyncFormAgree()
    {
        using var client = IshClient.Open(new ClientOptions());
        var blocking = client.CryptoSha256(Abc);
        var asynchronous = client.CryptoSha256Async(Abc).GetAwaiter().GetResult();
        Check.Equal(blocking.Sha256, asynchronous.Sha256, "async form");
    }

    [Test]
    public static void ACancellationReachesAHostToolAndFailsTheRun()
    {
        using var client = IshClient.Open(new ClientOptions());
        var cancel = new Cancellation();
        var saw = new ManualResetEventSlim();
        var handlers = new AgentHandlers
        {
            Tools = [new HostTool
            {
                Descriptor = new ToolDescriptor { Name = "echo", Description = "Echo", Parameters = System.Text.Json.JsonDocument.Parse("{}").RootElement },
                Handler = ToolHandler.Blocking((_, _, handlerCancel) =>
                {
                    _ = Task.Delay(50).ContinueWith(_ => cancel.Cancel());
                    for (var i = 0; i < 1000 && !handlerCancel.IsCancelled(); i++) Thread.Sleep(10);
                    if (handlerCancel.IsCancelled()) saw.Set();
                    return Json("\"stopped\"");
                }),
            }],
            Model = HostModel([0]),
        };
        var error = Check.Throws<IshException>(() => client.AgentRun(new AgentRunRequest { UserPrompt = "x" }, handlers, cancel), "cancelled run");
        Check.That(saw.Wait(TimeSpan.FromSeconds(5)), "the host tool saw the cancellation");
        Check.That(error.Message.Length > 0, "Rust's error message");
    }

    [Test]
    public static void AClosedClientFailsWithRustsError()
    {
        var client = IshClient.Open(new ClientOptions());
        client.Close();
        client.Close();
        var error = Check.Throws<ClientClosedException>(() => client.CryptoSha256(new CryptoSha256Request()), "closed client");
        Check.Equal("client_closed", error.Code, "code");
        Check.Equal("the ISH client is closed", error.Message, "message");
        Check.Equal("ClientClosed", error.Type, "type");
        Check.That(error.Details.Count == 0, "details are an empty object");
    }

    [Test]
    public static void ARequestRustRefusesFailsWithInvalidArgument()
    {
        using var client = IshClient.Open(new ClientOptions());
        var request = new ToolFromDescriptorsRequest { Descriptors = [new ToolDescriptor { Description = "Echo" }] };
        var error = Check.Throws<InvalidArgumentException>(() => client.ToolFromDescriptors(request), "a descriptor without a name");
        Check.Equal("invalid_argument", error.Code, "code");
    }

    [Test]
    public static void ANonFiniteNumberIsRefusedByRust()
    {
        using var client = IshClient.Open(new ClientOptions());
        var error = Check.Throws<InvalidArgumentException>(() => client.AgentRun(new AgentRunRequest { Timeout = double.NaN }, new AgentHandlers()), "non-finite number");
        Check.Equal("invalid_argument", error.Code, "code");
    }

    [Test]
    public static void AFacadeOwnsItsHandleAndCloseIsIdempotent()
    {
        using var client = IshClient.Open(new ClientOptions());
        var scratch = Scratchpad.Create(client, new ScratchpadCreateRequest());
        Check.That(scratch.HandleId().Length > 0, "a handle id");
        scratch.Close();
        scratch.Close();
        var error = Check.Throws<HandleClosedException>(() => scratch.HandleId(), "closed facade");
        Check.Equal("handle_closed", error.Code, "code");
    }

    [Test]
    public static void ACancelledPollEndsWithStreamCancelled()
    {
        using var client = IshClient.Open(new ClientOptions());
        var bus = client.EventsCreate(new EventsCreateRequest());
        var subscription = client.EventsSubscribe(new EventsSubscribeRequest { Handle = bus.Handle, Pattern = "*" }).Subscription;
        var cancellation = new Cancellation();
        _ = Task.Run(() =>
        {
            Thread.Sleep(100);
            cancellation.Cancel();
        });
        var error = Check.Throws<CancelledException>(() => client.EventsPoll(new EventsPollRequest { Subscription = subscription, WaitMs = 10_000 }, cancellation), "cancelled poll");
        Check.Equal("stream_cancelled", error.Code, "code");
    }

    [Test]
    public static void ABorrowedHandleIsNeverReleased()
    {
        using var client = IshClient.Open(new ClientOptions());
        using var owner = PersistenceStore.Create(client, new PersistenceCreateRequest());
        var borrowed = RunnerCheckpointStore.Borrow(client, owner.HandleId());
        borrowed.Close();
        Check.That(owner.HandleId().Length > 0, "the owner still holds its handle");
    }

    [Test]
    public static void AnOpenEnumCarriesAnyStringAndRustValidatesIt()
    {
        ProviderKind known = "openai_chat";
        Check.Equal("openai_chat", known.Value, "implicit conversion");
        Check.That(known == new ProviderKind("openai_chat"), "value equality");
        using var client = IshClient.Open(new ClientOptions());
        var error = Check.Throws<IshException>(() => client.AgentRun(
            new AgentRunRequest { UserPrompt = "x", Model = new ModelConfig { Provider = "no_such_provider", Name = "m" } }, new AgentHandlers()), "unknown provider");
        Check.That(error.Message.Length > 0, "Rust names the problem");
    }

    private static ModelHandler HostModel(int[] calls) => ModelHandler.Blocking((request, _, _) =>
    {
        var n = calls[0]++;
        var sawToolResult = (request.Messages ?? []).Any(m => m.Role == "tool");
        if (n == 0 && !sawToolResult)
        {
            return new ModelResponse
            {
                ToolCalls = [Host<ToolCall>("""{"id":"call_1","name":"echo","arguments":{"text":"hi"}}""")],
            };
        }
        return new ModelResponse { Content = "done" };
    });

    private static T Host<T>(string json) => JsonSerializer.Deserialize<T>(json)!;

    [Test]
    public static void AnAgentRunServesHostToolsAndAHostModel()
    {
        using var client = IshClient.Open(new ClientOptions());
        var seen = new List<JsonElement>();
        var handlers = new AgentHandlers
        {
            Tools = [new HostTool
            {
                Descriptor = new ToolDescriptor { Name = "echo", Description = "Echo", Parameters = System.Text.Json.JsonDocument.Parse("{}").RootElement },
                Handler = ToolHandler.Blocking((name, arguments, _) =>
                {
                    Check.Equal("echo", name, "tool name");
                    lock (seen) seen.Add(arguments);
                    return Json("\"echoed\"");
                }),
            }],
            Model = HostModel([0]),
        };
        var response = client.AgentRun(new AgentRunRequest { UserPrompt = "say hi" }, handlers);
        Check.Equal("done", response.Content, "content");
        Check.Equal(1L, response.ToolCallsCount, "tool calls");
        Check.Equal(1, seen.Count, "the host tool ran once");
    }

    [Test]
    public static void AnAsyncAgentRunAcceptsAsynchronousHandlers()
    {
        using var client = IshClient.Open(new ClientOptions());
        var handlers = new AgentHandlers
        {
            Tools = [new HostTool
            {
                Descriptor = new ToolDescriptor { Name = "echo", Description = "Echo", Parameters = System.Text.Json.JsonDocument.Parse("{}").RootElement },
                Handler = ToolHandler.Asynchronous(async (_, _, _) =>
                {
                    await Task.Delay(5);
                    return Json("\"echoed\"");
                }),
            }],
            Model = HostModel([0]),
        };
        var response = client.AgentRunAsync(new AgentRunRequest { UserPrompt = "x" }, handlers).GetAwaiter().GetResult();
        Check.Equal("done", response.Content, "content");
        Check.Equal(1L, response.ToolCallsCount, "tool calls");
    }

    [Test]
    public static void AFailingHostToolReportsItsOwnMessage()
    {
        using var client = IshClient.Open(new ClientOptions());
        var handlers = new AgentHandlers
        {
            Tools = [new HostTool
            {
                Descriptor = new ToolDescriptor { Name = "echo", Description = "Echo", Parameters = System.Text.Json.JsonDocument.Parse("{}").RootElement },
                Handler = ToolHandler.Blocking((_, _, _) => throw new IshException("boom")),
            }],
            Model = HostModel([0]),
        };
        var error = Check.Throws<HostCallbackFailedException>(() => client.AgentRun(
            new AgentRunRequest { UserPrompt = "x", ToolErrors = "raise" }, handlers), "failing tool");
        Check.Equal("host_callback_failed", error.Code, "code");
        Check.That(error.Message.Contains("boom"), error.Message);
    }

    [Test]
    public static void AnAgentStreamIteratesEventsAndReturnsTheResult()
    {
        using var client = IshClient.Open(new ClientOptions());
        var handlers = new AgentHandlers { Model = HostModel([1]) };
        using var stream = client.AgentStream(new AgentRunRequest { UserPrompt = "x" }, handlers);
        var events = stream.ToList();
        Check.That(events.Count > 0, "events");
        Check.That(stream.Next() is null && stream.Next() is null, "Rust answers after the end");
        Check.Equal("done", stream.Result()!.Content, "result");
        stream.Close();
        stream.Close();
    }

    [Test]
    public static async Task AnAgentStreamIteratesAsynchronously()
    {
        using var client = IshClient.Open(new ClientOptions());
        var handlers = new AgentHandlers { Model = HostModel([1]) };
        await using var stream = await client.AgentStreamAsync(new AgentRunRequest { UserPrompt = "x" }, handlers);
        var count = 0;
        await foreach (var _ in stream) count++;
        Check.That(count > 0, "events");
        Check.Equal("done", (await stream.ResultAsync())!.Content, "result");
    }

    [Test]
    public static void ANativeLibraryThatIsNotAFileIsRefused()
    {
        var error = Check.Throws<IshException>(() => IshClient.Open(new ClientOptions { NativeLibrary = "/no/such/libish_core.dylib" }), "missing library");
        Check.That(error.Code is "library_load_failed" or "library_already_loaded", $"unexpected host error code: {error.Code}");
        Check.That(error.Message.Contains("set ISH_NATIVE_LIBRARY or pass the library path") || error.Message.Contains("already loaded"), error.Message);
    }

    [Test]
    public static void TheAbiVersionIsRustsMajor()
    {
        using var client = IshClient.Open(new ClientOptions());
        Check.Equal(4u, (uint)client.AbiVersion().Major!.Value, "ABI major");
    }

    [Test]
    public static void AnAgentStreamPreservesHostCallbackCauseOnResult()
    {
        using var client = IshClient.Open(new ClientOptions());
        var cause = new InvalidOperationException("stream host boom");
        var handlers = new AgentHandlers { Model = ModelHandler.Blocking((_, _, _) => throw cause) };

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

        using var streamSync = client.AgentStream(new AgentRunRequest { UserPrompt = "x" }, handlers);
        var syncErr = Drain(streamSync);
        Check.That(ReferenceEquals(cause, syncErr.InnerException), "sync stream preserves host callback cause");

        using var streamAsync = client.AgentStreamAsync(new AgentRunRequest { UserPrompt = "x" }, handlers).GetAwaiter().GetResult();
        var asyncErr = DrainAsync(streamAsync).GetAwaiter().GetResult();
        Check.That(ReferenceEquals(cause, asyncErr.InnerException), "async stream preserves host callback cause");
    }

    [Test]
    public static void ANonStringOpenEnumFailsWithDecodeFailed()
    {
        var err = Check.Throws<CodecException>(() => JsonSerializer.Deserialize<ProviderKind>("123"), "non-string open enum");
        Check.Equal("decode_failed", err.Code, "code");
    }

    [Test]
    public static void ANulByteInLibraryPathFailsWithNulByte()
    {
        var err = Check.Throws<NativeCallException>(() => IshClient.Open(new ClientOptions { NativeLibrary = "bad\0path" }), "nul byte in path");
        Check.Equal("nul_byte", err.Code, "code");
    }

    [Test]
    public static void ATypedExceptionWithNullDetailsHasEmptyDetails()
    {
        var err = new ApprovalRequiredException("msg", null);
        Check.Equal(0, err.Details.Count, "empty details");
    }

    [Test]
    public static async Task CloseAsyncClosesTheClient()
    {
        var client = IshClient.Open(new ClientOptions());
        await client.CloseAsync();
        Check.That(client.IsClosed(), "client is closed after CloseAsync");
    }
}
