using System.Text;
using System.Text.Json;
using static Ish.Harness.Tests.PortSupport;

namespace Ish.Harness.Tests;

/// <summary>Ports of the McpServer, A2ARouter and ACPServer assertions of sdks/csharp/tests onto the generated host classes
/// (sdks/csharp/ish/Host.g.cs). Rust parses, dispatches and completes every message; each test pins what Rust answered
/// and which host handlers it chose to run, so a wrapper that answered locally or invoked the wrong handler fails.</summary>
public static class PortHostTests
{
    private static Dictionary<string, object?> Tool(string name, string? description = null)
    {
        var descriptor = new Dictionary<string, object?> { ["name"] = name };
        if (description is not null) descriptor["description"] = description;
        return descriptor;
    }

    private static JsonElement Rpc(McpServer server, string line) =>
        El(server.HandleRequest(line) ?? throw new CheckFailed($"no response for {line}"));

    private static string CallTool(string name, object? arguments = null, int id = 1) =>
        Raw(new { jsonrpc = "2.0", id, method = "tools/call", @params = new { name, arguments = arguments ?? new { } } });

    private static string Read(string uri, int id = 1) => Raw(new { jsonrpc = "2.0", id, method = "resources/read", @params = new { uri } });

    // ---- McpServer ----

    // Program.cs:143
    [Test]
    public static void PortMcpServerDuplicateNamesFirstRegistrationWins()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        var ran = new List<string>();
        server.AddTool(Tool("duplicate", "first description"), (_, _) => { ran.Add("first"); return "first"; });
        server.AddTool(Tool("duplicate", "second description"), (_, _) => { ran.Add("second"); return "second"; });
        var listed = Rpc(server, """{"jsonrpc":"2.0","id":2,"method":"tools/list"}""");
        var tools = listed.GetProperty("result").GetProperty("tools");
        Check.Equal(1, tools.GetArrayLength(), "Rust lists one descriptor per name (the first registration wins)");
        Check.Equal("first description", tools[0].GetProperty("description").GetString(), "listed descriptor");
        Check.Equal(0, ran.Count, "handlers run by a listing");
        var called = Rpc(server, CallTool("duplicate", id: 3));
        Check.Equal("first", called.GetProperty("result").GetProperty("content")[0].GetProperty("text").GetString(), "duplicate-name result");
        Check.That(ran.SequenceEqual(["first"]), $"handlers run: {string.Join(",", ran)}");
    }

    // Program.cs:154
    [Test]
    public static void PortMcpServerToolFailureUsesRustErrorResponse()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        server.AddTool(Tool("fail"), (_, _) => throw new InvalidOperationException("callback failed"));
        var response = Rpc(server, CallTool("fail", id: 3));
        Check.That(response.GetProperty("result").GetProperty("isError").GetBoolean(), $"callback failure did not use Rust's error response: {response}");
        Check.That(response.GetRawText().Contains("callback failed", StringComparison.Ordinal), $"the callback message is missing: {response}");
        Check.Equal(3, response.GetProperty("id").GetInt32(), "response id");
    }

    // Program.cs:291
    [Test]
    public static void PortMcpServerBinaryResourceIsBase64EncodedByRust()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        server.AddResource(new Dictionary<string, object?> { ["uri"] = "file://binary", ["name"] = "binary", ["mimeType"] = "application/octet-stream" },
            (_, _) => McpServer.BinaryContent([0, 127, 255, 10], "application/octet-stream"));
        var contents = Rpc(server, Read("file://binary")).GetProperty("result").GetProperty("contents")[0];
        Check.Equal("AH//Cg==", contents.GetProperty("blob").GetString(), "blob");
        Check.Equal("application/octet-stream", contents.GetProperty("mimeType").GetString(), "mime type");
        Check.Equal("file://binary", contents.GetProperty("uri").GetString(), "uri");
        var content = El(McpServer.BinaryContent([1, 2], null));
        Check.Equal("AQI=", content.GetProperty("base64").GetString(), "BinaryContent base64");
        Check.That(!content.TryGetProperty("mime_type", out _), "BinaryContent without a mime type must omit mime_type");
        Check.Equal("text/plain", El(McpServer.BinaryContent([1], "text/plain")).GetProperty("mime_type").GetString(), "BinaryContent mime_type");
    }

    // 0.1.2: a tool handler receives the call's arguments ({"q":1}), not Rust's callback action.
    [Test]
    public static void McpToolHandlerReceivesTheArguments()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        var seen = new List<string>();
        server.AddTool(Tool("echo"), (args, _) => { seen.Add(args.GetRawText()); return "e:" + args.GetRawText(); });
        server.AddTool(Tool("bare"), (args, _) => { seen.Add(args.GetRawText()); return "ok"; });
        var text = Rpc(server, CallTool("echo", new { q = 1 })).GetProperty("result").GetProperty("content")[0].GetProperty("text").GetString();
        Check.Equal("e:{\"q\":1}", text, "tool result");
        Rpc(server, """{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"bare"}}""");
        Check.That(seen.SequenceEqual(["{\"q\":1}", "{}"]), $"tool handler inputs: {string.Join(" ", seen)}");
    }

    // 0.1.2: a resource or template handler may return a byte[]; it is sent as binary content with the descriptor's mimeType.
    [Test]
    public static void McpResourceAndTemplateHandlersMayReturnBytes()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        server.AddResource(new Dictionary<string, object?> { ["uri"] = "file://raw", ["name"] = "raw", ["mimeType"] = "image/png" }, (_, _) => new byte[] { 0, 127, 255, 10 });
        server.AddTemplate(new Dictionary<string, object?> { ["uriTemplate"] = "file://bin/{id}", ["name"] = "bin" },
            async (args, _) => { await Task.Yield(); return System.Text.Encoding.UTF8.GetBytes(args.GetProperty("id").GetString()!); });
        var raw = Rpc(server, Read("file://raw")).GetProperty("result").GetProperty("contents")[0];
        Check.Equal("AH//Cg==", raw.GetProperty("blob").GetString(), "resource blob");
        Check.Equal("image/png", raw.GetProperty("mimeType").GetString(), "resource mime type");
        var bin = Rpc(server, Read("file://bin/hi", 2)).GetProperty("result").GetProperty("contents")[0];
        Check.Equal("aGk=", bin.GetProperty("blob").GetString(), "template blob");
    }

    // A resource handler receives Rust's {uri} input object.
    [Test]
    public static void McpResourceHandlerReceivesTheUri()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        server.AddResource(new Dictionary<string, object?> { ["uri"] = "file://doc", ["name"] = "doc" }, (input, _) => "read:" + input.GetProperty("uri").GetString());
        var contents = Rpc(server, Read("file://doc")).GetProperty("result").GetProperty("contents")[0];
        Check.Equal("read:file://doc", contents.GetProperty("text").GetString(), "resource reader input");
    }

    // The completion handler receives Rust's {reference, argument, context} input object.
    [Test]
    public static void McpCompletionHandlerReceivesReferenceArgumentAndContext()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        server.AddPrompt(new Dictionary<string, object?> { ["name"] = "greet", ["arguments"] = new[] { new { name = "who" } } }, (_, _) => new { messages = Array.Empty<object>() });
        string? seen = null;
        server.SetCompletion((input, _) =>
        {
            var context = input.TryGetProperty("context", out var value) ? value.ValueKind : JsonValueKind.Undefined;
            seen = $"{input.GetProperty("reference").GetProperty("name").GetString()}|{input.GetProperty("argument").GetProperty("value").GetString()}|{context}";
            return new[] { "alice" };
        });
        var completion = Rpc(server, """{"jsonrpc":"2.0","id":4,"method":"completion/complete","params":{"ref":{"type":"ref/prompt","name":"greet"},"argument":{"name":"who","value":"al"}}}""");
        Check.That(completion.GetRawText().Contains("alice", StringComparison.Ordinal), $"completion: {completion}");
        Check.That(seen is not null && seen.StartsWith("greet|al|", StringComparison.Ordinal), $"completion handler inputs: {seen}");
    }

    [Test]
    public static void PortMcpServerInvalidResourceContentsFailWithResourceReadFailed()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        server.AddResource(new Dictionary<string, object?> { ["uri"] = "file://bad", ["name"] = "bad" }, (_, _) => 42);
        var error = Rpc(server, Read("file://bad", 5)).GetProperty("error");
        Check.Equal(-32603, error.GetProperty("code").GetInt32(), "error code");
        Check.Equal("Resource read failed", error.GetProperty("message").GetString(), "error message");
    }

    [Test]
    public static void PortMcpServerInitializeReportsNameVersionAndInstructions()
    {
        using var client = new IshClient();
        var server = new McpServer(client, "port-server", "3.2.1");
        server.SetInstructions("be brief");
        var result = Rpc(server, """{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}""").GetProperty("result");
        Check.Equal("port-server", result.GetProperty("serverInfo").GetProperty("name").GetString(), "server name");
        Check.Equal("3.2.1", result.GetProperty("serverInfo").GetProperty("version").GetString(), "server version");
        Check.Equal("be brief", result.GetProperty("instructions").GetString(), "instructions");
        var defaults = new McpServer(client);
        var rustDefault = Rpc(defaults, """{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}""").GetProperty("result");
        Check.That(rustDefault.GetProperty("serverInfo").GetProperty("name").GetString() != "port-server", "Rust default name");
        Check.That(!rustDefault.TryGetProperty("instructions", out _), "no instructions unless set");
    }

    [Test]
    public static void PortMcpServerServesResourcesTemplatesPromptsAndCompletion()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        var seen = new Dictionary<string, JsonElement>();
        server.AddResource(new Dictionary<string, object?> { ["uri"] = "file://doc", ["name"] = "doc" }, (args, _) => { seen["resource"] = args.Clone(); return "document text"; });
        server.AddTemplate(new Dictionary<string, object?> { ["uriTemplate"] = "file://item/{id}", ["name"] = "item" }, (args, _) => { seen["template"] = args.Clone(); return "item text"; });
        server.AddPrompt(new Dictionary<string, object?> { ["name"] = "greet", ["arguments"] = new[] { new { name = "who", required = true } } },
            (args, _) => { seen["prompt"] = args.Clone(); return new { messages = new[] { new { role = "user", content = new { type = "text", text = "hello" } } } }; });
        server.SetCompletion((args, _) => { seen["completion"] = args.Clone(); return new[] { "alice", "alina" }; });

        var resource = Rpc(server, Read("file://doc")).GetProperty("result").GetProperty("contents")[0];
        Check.Equal("document text", resource.GetProperty("text").GetString(), "resource text");
        Check.Equal("""{"uri":"file://doc"}""", seen["resource"].GetRawText(), "resource handler input");

        var item = Rpc(server, Read("file://item/42", 2)).GetProperty("result").GetProperty("contents")[0];
        Check.Equal("item text", item.GetProperty("text").GetString(), "template text");
        Check.Equal("""{"id":"42"}""", seen["template"].GetRawText(), "template handler input (its arguments)");

        var prompt = Rpc(server, """{"jsonrpc":"2.0","id":3,"method":"prompts/get","params":{"name":"greet","arguments":{"who":"bob"}}}""").GetProperty("result");
        Check.Equal("hello", prompt.GetProperty("messages")[0].GetProperty("content").GetProperty("text").GetString(), "prompt message");
        Check.Equal("""{"who":"bob"}""", seen["prompt"].GetRawText(), "prompt handler input (its arguments)");

        var completion = Rpc(server, """{"jsonrpc":"2.0","id":4,"method":"completion/complete","params":{"ref":{"type":"ref/prompt","name":"greet"},"argument":{"name":"who","value":"al"}}}""");
        Check.That(completion.GetRawText().Contains("alice", StringComparison.Ordinal) && completion.GetRawText().Contains("alina", StringComparison.Ordinal), $"completion values: {completion}");
        Check.That(!seen["completion"].TryGetProperty("callback_id", out _), "completion handler gets no action envelope");
        Check.Equal("greet", seen["completion"].GetProperty("reference").GetProperty("name").GetString(), "completion reference");
        Check.Equal("al", seen["completion"].GetProperty("argument").GetProperty("value").GetString(), "completion argument value");

        var templates = Rpc(server, """{"jsonrpc":"2.0","id":5,"method":"resources/templates/list"}""").GetProperty("result").GetProperty("resourceTemplates");
        Check.Equal("file://item/{id}", templates[0].GetProperty("uriTemplate").GetString(), "listed template");
        Check.Equal("greet", Rpc(server, """{"jsonrpc":"2.0","id":6,"method":"prompts/list"}""").GetProperty("result").GetProperty("prompts")[0].GetProperty("name").GetString(), "listed prompt");
        Check.Equal("file://doc", Rpc(server, """{"jsonrpc":"2.0","id":7,"method":"resources/list"}""").GetProperty("result").GetProperty("resources")[0].GetProperty("uri").GetString(), "listed resource");
    }

    [Test]
    public static void PortMcpServerCompletionHandlerIsOptional()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        server.AddPrompt(new Dictionary<string, object?> { ["name"] = "greet", ["arguments"] = new[] { new { name = "who" } } }, (_, _) => new { messages = Array.Empty<object>() });
        var response = Rpc(server, """{"jsonrpc":"2.0","id":4,"method":"completion/complete","params":{"ref":{"type":"ref/prompt","name":"greet"},"argument":{"name":"who","value":"al"}}}""");
        Check.That(response.TryGetProperty("error", out _) || response.GetProperty("result").GetRawText().Contains("\"values\":[]", StringComparison.Ordinal), $"completion without a handler: {response}");
    }

    [Test]
    public static void PortMcpServerNotificationReturnsNullAndMalformedLineIsAParseError()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        Check.That(server.HandleRequest("""{"jsonrpc":"2.0","method":"notifications/initialized"}""") is null, "a notification needs no response");
        Check.That(server.HandleRequest(J("""{"jsonrpc":"2.0","method":"notifications/initialized"}""")) is null, "a notification object needs no response");
        var parse = Rpc(server, "{not json").GetProperty("error");
        Check.Equal(-32700, parse.GetProperty("code").GetInt32(), "parse error code");
        Check.Equal("Parse error", parse.GetProperty("message").GetString(), "parse error message");
        var unknown = Rpc(server, CallTool("nope", id: 10)).GetProperty("error");
        Check.Equal(-32602, unknown.GetProperty("code").GetInt32(), "unknown tool code");
    }

    [Test]
    public static void PortMcpServerAcceptsRequestObjectsAndRawLines()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        server.AddTool(Tool("echo"), (args, _) => args.GetProperty("v").GetInt32() * 2);
        var line = CallTool("echo", new { v = 21 }, 7);
        foreach (var request in new object[] { line, J(line), JsonSerializer.Deserialize<Dictionary<string, object?>>(line, IshJson.Options)! })
        {
            var response = El(server.HandleRequest(request));
            Check.Equal("42", response.GetProperty("result").GetProperty("content")[0].GetProperty("text").GetString(), $"result for {request.GetType().Name}");
            Check.Equal(7, response.GetProperty("id").GetInt32(), "id");
        }
        Check.Equal("42", El(server.HandleRequestAsync(line).GetAwaiter().GetResult()).GetProperty("result").GetProperty("content")[0].GetProperty("text").GetString(), "async result");
    }

    [Test]
    public static void PortMcpServerServeStdioAnswersEveryRequestLine()
    {
        using var client = new IshClient();
        var server = new McpServer(client, "stdio", "1.0");
        server.AddTool(Tool("echo"), (args, _) => "pong");
        var input = string.Join("\n",
            """{"jsonrpc":"2.0","id":1,"method":"tools/list"}""",
            """{"jsonrpc":"2.0","method":"notifications/initialized"}""",
            "{not json",
            CallTool("echo", id: 2)) + "\n";
        var output = new StringWriter { NewLine = "\n" };
        server.ServeStdio(new StringReader(input), output);
        var lines = output.ToString().Split('\n', StringSplitOptions.RemoveEmptyEntries);
        Check.Equal(3, lines.Length, "one line per answered message: " + output);
        Check.Equal("echo", J(lines[0]).GetProperty("result").GetProperty("tools")[0].GetProperty("name").GetString(), "tools/list line");
        Check.Equal(-32700, J(lines[1]).GetProperty("error").GetProperty("code").GetInt32(), "malformed line");
        Check.Equal("pong", J(lines[2]).GetProperty("result").GetProperty("content")[0].GetProperty("text").GetString(), "tools/call line");
        Check.That(output.ToString().EndsWith('\n'), "responses are newline terminated");

        using var inStream = new MemoryStream(Encoding.UTF8.GetBytes(CallTool("echo", id: 9) + "\n"));
        using var outStream = new MemoryStream();
        server.ServeStdio(inStream, outStream);
        Check.Equal(9, J(Encoding.UTF8.GetString(outStream.ToArray()).Trim()).GetProperty("id").GetInt32(), "stream framing");

        using var cancelled = new CancellationTokenSource();
        cancelled.Cancel();
        Check.Throws<CancelledException>(() => server.ServeStdio(new StringReader(input), new StringWriter(), cancelled.Token), "cancelled stdio loop (Rust cancels the loop)");
    }

    [Test]
    public static void PortMcpServerRejectsDescriptorsWithoutAKeyOrAHandler()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        HostHandler handler = (_, _) => null;
        Check.Throws<ArgumentException>(() => server.AddTool(new Dictionary<string, object?> { ["description"] = "no name" }, handler), "tool without a name");
        Check.Throws<ArgumentException>(() => server.AddTool(new Dictionary<string, object?> { ["name"] = 1 }, handler), "tool with a numeric name");
        Check.Throws<ArgumentException>(() => server.AddResource(new Dictionary<string, object?> { ["name"] = "r" }, handler), "resource without a uri");
        Check.Throws<ArgumentException>(() => server.AddTemplate(new Dictionary<string, object?> { ["name"] = "t" }, handler), "template without a uriTemplate");
        Check.Throws<ArgumentException>(() => server.AddPrompt(new Dictionary<string, object?> { ["description"] = "p" }, handler), "prompt without a name");
        Check.Throws<ArgumentNullException>(() => server.AddTool(Tool("x"), null!), "tool without a handler");
        Check.Throws<ArgumentNullException>(() => server.SetCompletion((HostHandler)null!), "completion without a handler");
        Check.Equal(0, Rpc(server, """{"jsonrpc":"2.0","id":1,"method":"tools/list"}""").GetProperty("result").GetProperty("tools").GetArrayLength(), "rejected descriptors are not listed");
    }

    [Test]
    public static void PortMcpServerListedToolWithoutAHandlerIsAnErrorFromRust()
    {
        using var client = new IshClient();
        var response = client.McpServerHandle(new McpServerHandleRequest
        {
            Request = J(CallTool("orphan", id: 4)), Tools = [Tool("orphan")],
        }, new HostHandlers());
        var body = El(response.Response);
        Check.That(body.TryGetProperty("error", out _) || body.GetProperty("result").GetProperty("isError").GetBoolean(), $"a tool with no registered handler must fail in Rust: {body}");
    }

    [Test]
    public static void PortHostHandlersTableDispatchesByNameAndRefusesUnknownNames()
    {
        using var client = new IshClient();
        var order = new List<string>();
        var handlers = new HostHandlers();
        handlers.Add("tool:a", (_, _) => { order.Add("a"); return "A"; });
        handlers.Add("tool:b", (_, _) => { order.Add("b"); return "B"; });
        var request = new McpServerHandleRequest { Tools = [Tool("a"), Tool("b")], Request = J(CallTool("b", id: 1)) };
        Check.Equal("B", El(client.McpServerHandle(request, handlers).Response).GetProperty("result").GetProperty("content")[0].GetProperty("text").GetString(), "handler b");
        Check.That(order.SequenceEqual(["b"]), $"only the selected handler runs: {string.Join(",", order)}");
        var async = client.McpServerHandleAsync(request with { Request = J(CallTool("a", id: 2)) }, handlers).GetAwaiter().GetResult();
        Check.Equal("A", El(async.Response).GetProperty("result").GetProperty("content")[0].GetProperty("text").GetString(), "async handler a");
        Check.That(order.SequenceEqual(["b", "a"]), $"handler order: {string.Join(",", order)}");
    }

    // ---- A2ARouter ----

    // OpsMutationChecks.cs:57
    [Test]
    public static void PortA2ARouterRunsTheRecipientEndpointRustRouted()
    {
        using var client = new IshClient();
        using var router = new A2ARouter(client);
        var received = new List<JsonElement>();
        router.RegisterEndpoint("worker", (message, _) =>
        {
            received.Add(message.Clone());
            return $"received: {message.GetProperty("payload").GetProperty("task").GetString()}";
        });
        router.RegisterEndpoint("other", (_, _) => throw new CheckFailed("the wrong endpoint ran"));
        var sent = router.Request("client", "worker", "delegate", new { task = "review" });
        Check.Equal(A2aMessageSendResponseStatus.Dispatched, sent.Status, "status");
        Check.Equal("received: review", El(sent.Result).GetString(), "endpoint answer");
        Check.Equal(1, received.Count, "endpoint calls");
        Check.Equal("client", received[0].GetProperty("sender").GetString(), "sender");
        Check.Equal("worker", received[0].GetProperty("recipient").GetString(), "recipient");
        Check.Equal("delegate", received[0].GetProperty("action").GetString(), "action");
        Check.Equal(1, router.History().Count, "Rust recorded the message");

        var reply = router.Send(router.CreateMessage("a", "worker", "ping", new { task = "again" }));
        Check.Equal("received: again", El(reply.Result).GetString(), "Send of a created message");
        Check.Equal("received: async", El(router.SendAsync(router.CreateMessage("a", "worker", "ping", new { task = "async" })).GetAwaiter().GetResult().Result).GetString(), "SendAsync");
    }

    [Test]
    public static void PortA2ARouterUnknownRecipientIsReportedByRustAndRunsNoHandler()
    {
        using var client = new IshClient();
        using var router = new A2ARouter(client);
        router.RegisterEndpoint("worker", (_, _) => throw new CheckFailed("a handler ran for an unknown recipient"));
        var sent = router.Request("client", "missing", "delegate", new { task = "review" });
        Check.Equal(A2aMessageSendResponseStatus.UnknownRecipient, sent.Status, "status");
        Check.That(sent.Error is not null && sent.Error.Contains("missing", StringComparison.Ordinal), $"error text: {sent.Error}");
        Check.That(sent.Result is null, "no result for an unknown recipient");
    }

    [Test]
    public static void PortA2ARouterHistoryFullIsReportedByRustAndRunsNoHandler()
    {
        using var client = new IshClient();
        using var router = new A2ARouter(client, maxBytes: 20);
        router.RegisterEndpoint("bob", (_, _) => throw new CheckFailed("a handler ran for a message Rust could not record"));
        var sent = router.Request("a", "bob", "ping", "this message is too large");
        Check.Equal(A2aMessageSendResponseStatus.HistoryFull, sent.Status, "status");
        Check.Equal(0, router.History().Count, "nothing recorded");
    }

    // OpsCoverageChecks.cs:68
    [Test]
    public static void PortA2ARouterUnregisterAppendHistoryAndClear()
    {
        using var client = new IshClient();
        using var router = new A2ARouter(client);
        var calls = 0;
        router.RegisterEndpoint("worker", (_, _) => { calls++; return "ok"; });
        Check.That(router.UnregisterEndpoint("worker"), "Rust did not remove the registered A2A endpoint");
        Check.That(!router.UnregisterEndpoint("worker"), "Rust reported removing an A2A endpoint twice");
        var message = router.CreateMessage("a", "b", "ping", new { n = 1 }, "corr-1");
        Check.Equal("corr-1", El(message).GetProperty("correlation_id").GetString(), "correlation id");
        Check.That(router.AppendMessage(message), "Rust did not append the A2A message");
        Check.Equal(1, router.History().Count, "Rust did not retain the A2A message");
        Check.Equal(1, router.History("corr-1").Count, "history by correlation id");
        Check.Equal(0, router.History("other").Count, "history of another correlation id");
        Check.Equal(1, router.History(limit: 1).Count, "history limit");
        var after = router.Request("client", "worker", "ping", new { n = 2 });
        Check.Equal(A2aMessageSendResponseStatus.UnknownRecipient, after.Status, "a removed endpoint is unknown to Rust");
        Check.Equal(0, calls, "a dropped handler never runs");
        router.Clear();
        Check.Equal(0, router.History().Count, "Rust did not clear the A2A history");
    }

    [Test]
    public static void PortA2ARouterSingleCapacityKeepsTheNewestMessage()
    {
        using var client = new IshClient();
        using var router = new A2ARouter(client, maxMessages: 1);
        router.RegisterEndpoint("worker", (_, _) => "accepted");
        router.Request("client", "worker", "delegate", new { task = "first" });
        router.Request("client", "worker", "delegate", new { task = "second" });
        var history = router.History();
        Check.Equal(1, history.Count, "capacity");
        Check.Equal("second", El(history[0]).GetProperty("payload").GetProperty("task").GetString(), "kept message");
    }

    [Test]
    public static void PortA2ARouterEndpointFailureFailsTheSend()
    {
        using var client = new IshClient();
        using var router = new A2ARouter(client);
        router.RegisterEndpoint("worker", (_, _) => throw new InvalidOperationException("endpoint exploded"));
        var failure = Check.Throws<IshException>(() => router.Request("a", "worker", "ping", new { }), "endpoint failure");
        Check.That(failure.Message.Contains("endpoint exploded", StringComparison.Ordinal), $"failure text: {failure.Message}");
    }

    // ---- ACPServer ----

    [Test]
    public static void PortAcpServerPromptTurnIsCompletedByRust()
    {
        using var client = new IshClient();
        var turns = new List<(string Prompt, string Session)>();
        using var acp = new ACPServer(client);
        acp.SetRunner((prompt, session, _) => { turns.Add((prompt, session)); return $"handled: {prompt}"; });
        var initialized = acp.HandleRPC("""{"jsonrpc":"2.0","id":3,"method":"initialize"}""")!.Value;
        Check.Equal(3, initialized.GetProperty("id").GetInt32(), "initialize id");
        var created = acp.HandleRPC("""{"jsonrpc":"2.0","id":4,"method":"session/create"}""")!.Value;
        var sessionId = created.GetProperty("result").GetProperty("sessionId").GetString()!;
        Check.Equal(0, turns.Count, "planning messages do not run the agent");
        Check.Equal("ready", acp.SessionStatus(sessionId), "status before the turn");
        var prompted = acp.HandleRPC(Raw(new { jsonrpc = "2.0", id = 5, method = "session/prompt", @params = new { sessionId, prompt = "check build" } }))!.Value;
        Check.Equal("handled: check build", prompted.GetProperty("result").GetProperty("response").GetString(), "turn response");
        Check.Equal(5, prompted.GetProperty("id").GetInt32(), "prompt id");
        Check.That(turns.Count == 1 && turns[0].Prompt == "check build" && turns[0].Session == sessionId, $"runner calls: {string.Join(",", turns)}");
        Check.Equal("ready", acp.SessionStatus(sessionId), "status after the turn");
        Check.That(acp.SessionStatus("sess_unknown") is null, "Rust does not know this session");
    }

    [Test]
    public static void PortAcpServerInvalidRequestAndRunnerFailureAreRustAnswers()
    {
        using var client = new IshClient();
        using var acp = new ACPServer(client);
        acp.SetRunner((ACPAgentRunner)((_, _, _) => throw new InvalidOperationException("agent exploded")));
        var invalid = acp.HandleRPC("{}")!.Value;
        Check.That(invalid.TryGetProperty("error", out _), $"invalid request: {invalid}");
        var sessionId = acp.HandleRPC("""{"jsonrpc":"2.0","id":4,"method":"session/create"}""")!.Value.GetProperty("result").GetProperty("sessionId").GetString()!;
        // A runner failure is a JSON-RPC error answer, and the server keeps serving.
        var prompt = Raw(new { jsonrpc = "2.0", id = 5, method = "session/prompt", @params = new { sessionId, prompt = "go" } });
        var failed = acp.HandleRPC(prompt)!.Value;
        var error = failed.GetProperty("error");
        Check.Equal(-32603, error.GetProperty("code").GetInt32(), "error code");
        Check.That(error.GetProperty("message").GetString()!.Contains("agent exploded", StringComparison.Ordinal), $"failure text: {failed}");
        Check.That(!failed.TryGetProperty("result", out _), $"a failed turn has no result: {failed}");
        Check.That(acp.HandleRPC(prompt)!.Value.TryGetProperty("error", out _), "the server keeps serving");
        Check.Throws<ArgumentNullException>(() => acp.SetRunner((ACPAgentRunner)null!), "runner is required");
    }
}
