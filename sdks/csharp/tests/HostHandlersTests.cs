using System.Text.Json;
using static Ish.Harness.Tests.PortSupport;

namespace Ish.Harness.Tests;

/// <summary>HostHandlers: Rust keeps the table's names (host.handlers.add); handler calls keep the call forms and threads
/// they had before the table moved to Rust.</summary>
public static class HostHandlersTests
{
    private static A2aMessageSendRequest Message(IshClient client)
    {
        var handle = client.A2aCreate(new A2aCreateRequest()).Handle;
        client.A2aEndpointRegister(new A2aEndpointRegisterRequest { Handle = handle, Name = "worker" });
        var created = client.A2aMessageCreate(new A2aMessageCreateRequest { Handle = handle, Sender = "c", Recipient = "worker", Action = "a" });
        var message = JsonSerializer.Deserialize<Dictionary<string, object?>>(Raw(created.Message), IshJson.Options)!;
        return new A2aMessageSendRequest { Handle = handle, Message = message };
    }

    [Test]
    public static void RustKeepsTheNamesAndTheTableIsReadOnly()
    {
        var table = new HostHandlers(new Dictionary<string, HostHandler> { ["b"] = (_, _) => 1 });
        table.Add("a", (_, _) => 2);
        table.Add("b", (_, _) => 3);
        Check.That(table.Names.SequenceEqual(["b", "a"]), $"names: {string.Join(",", table.Names)}");
        Check.Equal("invalid_argument", Check.Throws<InvalidArgumentException>(() => table.Add("", (_, _) => 1), "empty name").Code, "Rust's code");
        Check.Throws<InvalidArgumentException>(() => new HostHandlers(new Dictionary<string, HostHandler> { [""] = (_, _) => 1 }), "empty name");
        Check.Equal("handler is required", Check.Throws<InvalidArgumentException>(() => table.Add("c", (HostHandler)null!), "null handler").Message, "Rust's message");
        var asynchronous = new HostHandlers(new Dictionary<string, AsyncHostHandler> { ["x"] = (_, _) => ValueTask.FromResult<object?>(1) });
        Check.That(asynchronous.Names.SequenceEqual(["x"]), "a table of asynchronous handlers");
    }

    [Test]
    public static async Task ABlockingCallRefusesAPendingAsyncHandler()
    {
        using var client = new IshClient();
        var handlers = new HostHandlers();
        handlers.Add("worker", async (_, token) => { await Task.Delay(5, token); return 1; });
        var error = Check.Throws<AsyncHandlerInSyncCallException>(() => client.A2aMessageSend(Message(client), handlers), "blocking: a pending task is refused");
        Check.Equal("async_handler_in_sync_call", error.Code, "Rust's code");
        Check.Equal(A2aMessageSendResponseStatus.Dispatched, (await client.A2aMessageSendAsync(Message(client), handlers)).Status, "async: the task is awaited");
        var completed = new HostHandlers(new Dictionary<string, AsyncHostHandler> { ["worker"] = (_, _) => ValueTask.FromResult<object?>(1) });
        Check.Equal(A2aMessageSendResponseStatus.Dispatched, client.A2aMessageSend(Message(client), completed).Status, "blocking: a completed task is served");
    }

    [Test]
    public static void HandlersRunOffTheCallingThread()
    {
        using var client = new IshClient();
        var ran = -1;
        var handlers = new HostHandlers();
        handlers.Add("worker", (_, _) => { ran = Environment.CurrentManagedThreadId; return 1; });
        Check.Equal(A2aMessageSendResponseStatus.Dispatched, client.A2aMessageSend(Message(client), handlers).Status, "dispatched");
        Check.That(ran != -1 && ran != Environment.CurrentManagedThreadId, $"the handler ran on thread {ran}, the caller is {Environment.CurrentManagedThreadId}");
    }
}
