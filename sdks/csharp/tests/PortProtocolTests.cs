using System.Net;
using System.Text;
using System.Text.Json;
using static Ish.Harness.Tests.PortSupport;

namespace Ish.Harness.Tests;

/// <summary>Ports of the MCP, A2A, AG-UI, remote agent, decision and transport assertions of sdks/csharp/tests.
///
/// The old McpServer paired one Rust planning operation (mcp.server.dispatch) with a host callback and one Rust
/// completion operation (mcp.server.complete_result). The generated SDK has no such class, so these tests drive the same
/// operations in the same order (<see cref="McpServe"/>) and keep every assertion on what Rust returns.</summary>
public static class PortProtocolTests
{
    private sealed record McpTools(
        IReadOnlyList<IReadOnlyDictionary<string, object?>>? Tools = null,
        IReadOnlyList<IReadOnlyDictionary<string, object?>>? Resources = null);

    /// <summary>The dispatch -> host callback -> complete sequence of the old McpServer.HandleRequestAsync. Rust names the
    /// callback and builds every response; the host only runs the callback it is told to run.</summary>
    private static JsonElement? McpServe(IshClient client, JsonElement request, McpTools descriptors,
        Func<string, JsonElement, object?> callbacks, out List<string> called)
    {
        var order = new List<string>();
        called = order;
        var dispatched = client.McpServerDispatch(new McpServerDispatchRequest
        {
            Request = request, Tools = descriptors.Tools, Resources = descriptors.Resources, ServerName = "port-test", ServerVersion = "1.0.0",
        });
        var action = El(dispatched.Extra);
        var kind = action.GetProperty("action").GetString();
        if (kind == "ignore") return null;
        if (kind == "respond") return action.GetProperty("response").Clone();
        var callbackId = action.GetProperty("callback_id").GetString()!;
        order.Add(callbackId);
        object? result = null;
        string? failure = null;
        try { result = callbacks(callbackId, action); }
        catch (Exception error) { failure = error.Message; }
        var completed = client.McpServerCompleteResult(new McpServerCompleteResultRequest
        {
            Id = action.GetProperty("id"),
            Result = result,
            Action = JsonSerializer.Deserialize<McpServerCompleteResultRequestAction>(action.GetRawText(), IshJson.Options),
            CallbackError = failure is not null,
            CallbackErrorMessage = failure ?? "",
            ServerName = "port-test", ServerVersion = "1.0.0",
        });
        return El(completed.Extra);
    }

    private static IReadOnlyDictionary<string, object?> Descriptor(string name, string? description = null, string? mime = null, string? uri = null) =>
        new Dictionary<string, object?> { [uri is null ? "name" : "uri"] = uri ?? name, ["name"] = name, ["description"] = description, ["mimeType"] = mime };

    // Program.cs:68
    [Test]
    public static void PortEmptyOperationNameIsRejectedByRust()
    {
        using var client = new IshClient();
        ExpectIshError(() => client.Invoke(""), "Unknown operation ''", "empty operation name");
    }

    // Program.cs:135
    [Test]
    public static void PortMcpCompleteToolDefaultsEqualExplicitDefaults()
    {
        using var client = new IshClient();
        var id = JsonDocument.Parse("1").RootElement;
        var implicitCompletion = client.McpServerCompleteTool(new McpServerCompleteToolRequest { Id = id, Text = "ok" });
        var explicitCompletion = client.McpServerCompleteTool(new McpServerCompleteToolRequest { Id = id, Text = "ok", IsError = false, Modern = false });
        Check.Equal(Raw(implicitCompletion.Extra), Raw(explicitCompletion.Extra), "completion with and without the default options");
        Check.Equal("ok", El(implicitCompletion.Extra).GetProperty("result").GetProperty("content")[0].GetProperty("text").GetString(), "completion text");
    }

    // Program.cs:143
    [Test]
    public static void PortMcpToolsListKeepsDuplicateDescriptorsForRust()
    {
        using var client = new IshClient();
        var tools = new McpTools(Tools: [Descriptor("duplicate"), Descriptor("duplicate")]);
        var response = McpServe(client, J("""{"jsonrpc":"2.0","id":2,"method":"tools/list"}"""), tools, (_, _) => null, out var called);
        Check.That(response.HasValue && response.Value.GetProperty("result").GetProperty("tools").GetArrayLength() == 2, "Rust filtered duplicate descriptors or the host did before Rust");
        Check.Equal(0, called.Count, "callbacks for a listing");

        // tools/call for the duplicated name: Rust names exactly one callback (the old host kept the first handler).
        var call = McpServe(client, J("""{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"duplicate","arguments":{}}}"""), tools,
            (id, _) => id == "tool:duplicate" ? "first" : throw new InvalidOperationException("unexpected callback " + id), out called);
        Check.That(called.SequenceEqual(["tool:duplicate"]), $"Rust should plan one callback for the duplicated name: {string.Join(",", called)}");
        Check.That(call.HasValue && call.Value.GetRawText().Contains("first"), $"unexpected tools/call response {call}");
    }

    // Program.cs:154
    [Test]
    public static void PortMcpCallbackFailureUsesRustErrorResponse()
    {
        using var client = new IshClient();
        var response = McpServe(client, J("""{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"fail","arguments":{}}}"""),
            new McpTools(Tools: [Descriptor("fail")]), (_, _) => throw new InvalidOperationException("callback failed"), out _);
        Check.That(response.HasValue && response.Value.GetProperty("result").GetProperty("isError").GetBoolean(), $"callback failure did not use Rust's error response: {response}");
        Check.That(response!.Value.GetRawText().Contains("callback failed"), $"the callback message is missing: {response}");
    }

    // Program.cs:164
    [Test]
    public static void PortTraceparentDefaultFlagsEqualExplicitDefault()
    {
        using var client = new IshClient();
        var implicitFlags = client.TraceContextFormat(new TraceContextFormatRequest { TraceId = "0123456789abcdef0123456789abcdef", ParentId = "0123456789abcdef" });
        var explicitFlags = client.TraceContextFormat(new TraceContextFormatRequest { TraceId = "0123456789abcdef0123456789abcdef", ParentId = "0123456789abcdef", TraceFlags = "01" });
        Check.Equal(explicitFlags.Traceparent, implicitFlags.Traceparent, "traceparent with default flags");
        Check.Equal("00-0123456789abcdef0123456789abcdef-0123456789abcdef-01", implicitFlags.Traceparent, "formatted traceparent");
    }

    // Program.cs:212
    [Test]
    public static void PortMcpInitializeUsesRustDefaultsAndExplicitOverrides()
    {
        using var client = new IshClient();
        var id = JsonDocument.Parse("7").RootElement;
        var empty = JsonDocument.Parse("{}").RootElement;
        var defaults = client.McpClientRequest(new McpClientRequestRequest { Id = id, Method = "initialize", Params = empty });
        var again = client.McpClientRequest(new McpClientRequestRequest { Id = id, Method = "initialize", Params = empty });
        Check.Equal(Raw(defaults), Raw(again), "the omitted initialization metadata is Rust's default");
        var defaultParams = El(defaults.Params);
        Check.That(defaultParams.TryGetProperty("protocolVersion", out var version) && version.GetString()!.Length > 0
            && defaultParams.GetProperty("clientInfo").GetProperty("name").GetString()!.Length > 0, $"Rust did not add initialization metadata: {defaultParams}");

        var explicitParams = El(client.McpClientRequest(new McpClientRequestRequest
        {
            Id = id, Method = "initialize", Params = empty, ProtocolVersion = "2025-11-25", ClientName = "sdk-test", ClientVersion = "1.2.3",
        }).Params);
        Check.Equal("2025-11-25", explicitParams.GetProperty("protocolVersion").GetString(), "explicit protocol version");
        Check.Equal("sdk-test", explicitParams.GetProperty("clientInfo").GetProperty("name").GetString(), "explicit client name");
        Check.Equal("1.2.3", explicitParams.GetProperty("clientInfo").GetProperty("version").GetString(), "explicit client version");
    }

    // The stdio MCP peer of the old --mcp-timeout-test-server mode (Program.cs:1): answers every request after a delay.
    internal static string[] StdioPeer(string directory, int delayMilliseconds)
    {
        var script = Path.Combine(directory, "mcp_peer.py");
        File.WriteAllText(script, """
            import json, sys, time
            delay = int(sys.argv[1]) / 1000.0
            for line in sys.stdin:
                message = json.loads(line)
                if "id" not in message:
                    continue
                if delay:
                    time.sleep(delay)
                method = message.get("method")
                if method == "server/discover":
                    result = {"supportedVersions": ["2026-07-28"]}
                elif method == "tools/list":
                    result = {"tools": [{"name": "echo", "description": "Echo input"}]}
                elif method == "tools/call":
                    result = {"content": [{"type": "text", "text": "shared transport works"}]}
                else:
                    result = {}
                print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
            """);
        return ["python3", script, delayMilliseconds.ToString()];
    }

    // Program.cs:252
    [Test]
    public static void PortMcpStdioTransportDefaultAndExplicitTimeout()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        var command = StdioPeer(dir.Path, 100);
        using (var transport = client.McpTransportStartStdioHandle(new McpTransportStartStdioRequest { Command = command }))
        {
            var tools = El(transport.Call(new McpTransportCallRequest { Action = McpTransportCallRequestAction.ListTools }).Extra).GetProperty("tools");
            Check.Equal("echo", tools[0].GetProperty("name").GetString(), "tool through Rust's omitted 30 second default");
        }
        var error = Check.Throws<IshException>(() =>
        {
            using var transport = client.McpTransportStartStdioHandle(new McpTransportStartStdioRequest { Command = command, Timeout = 0.01 });
            transport.Call(new McpTransportCallRequest { Action = McpTransportCallRequestAction.ListTools });
        }, "explicit MCP timeout");
        Check.That(error.Message.Contains("timed out", StringComparison.OrdinalIgnoreCase), $"explicit MCP timeout failed for another reason: {error.Message}");
    }

    // Program.cs:291
    [Test]
    public static void PortMcpResourceBytesAreEncodedByRust()
    {
        using var client = new IshClient();
        var resources = new McpTools(Resources: [Descriptor("binary", mime: "application/octet-stream", uri: "file://binary")]);
        var response = McpServe(client, J("""{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"file://binary"}}"""), resources,
            (id, action) => id == "resource:file://binary"
                ? new Dictionary<string, object?> { ["bytes"] = new int[] { 0, 127, 255, 10 }, ["mime_type"] = El(action).TryGetProperty("mime_type", out var mime) ? mime : (object?)null }
                : throw new InvalidOperationException("unexpected callback " + id), out _)
            ?? throw new CheckFailed("MCP binary resource returned no response");
        Check.Equal("AH//Cg==", response.GetProperty("result").GetProperty("contents")[0].GetProperty("blob").GetString(), "Rust-encoded blob");
    }

    // OpsCoverageChecks.cs:66
    [Test]
    public static void PortOpsA2aStateAndMcpClientHelpers()
    {
        using var client = new IshClient();
        using var router = client.A2aCreateHandle();
        router.EndpointRegister(new A2aEndpointRegisterRequest { Name = "worker" });
        Check.That(router.EndpointUnregister(new A2aEndpointUnregisterRequest { Name = "worker" }).Removed == true, "Rust did not remove the registered A2A endpoint");
        Check.That(router.EndpointUnregister(new A2aEndpointUnregisterRequest { Name = "worker" }).Removed != true, "Rust reported removing an A2A endpoint twice");
        var message = router.MessageCreate(new A2aMessageCreateRequest { Sender = "a", Recipient = "b", Action = "ping", Payload = new { n = 1 } }).Message;
        Check.That(router.MessageAppend(new A2aMessageAppendRequest { Message = message }).Appended, "Rust did not append the A2A message");
        Check.Equal(1, router.History().Messages.Count, "retained A2A messages");
        router.Clear();
        Check.Equal(0, router.History().Messages.Count, "A2A history after clear");

        var notification = client.McpClientNotification(new McpClientNotificationRequest { Method = "notifications/ready", Params = J("{}") });
        Check.That(notification.Method == "notifications/ready" && notification.Jsonrpc == "2.0", "Rust did not build the MCP notification");
        var routed = client.McpClientRouteResponse(new McpClientRouteResponseRequest { ResponseJson = """{"jsonrpc":"2.0","id":7,"result":{"ok":true}}""" });
        Check.Equal(7, El(routed.Id).GetInt32(), "routed response id");
        Check.Equal("hello", client.McpClientToolText(new McpClientToolTextRequest { Result = J("""{"content":[{"type":"text","text":"hello"}]}""") }).Text, "tool text");
        var page = new Dictionary<string, object?> { ["tools"] = new[] { new { name = "a" } }, ["nextCursor"] = "c1" };
        var items = El(client.McpClientCatalog(new McpClientCatalogRequest { Kind = McpClientCatalogRequestKind.Tools, Result = page }).Extra).GetProperty("items");
        Check.That(items.GetArrayLength() == 1 && items[0].GetProperty("name").GetString() == "a", "Rust did not read the MCP catalog");
        Check.Equal("c1", client.McpClientCatalogPage(new McpClientCatalogPageRequest { Kind = McpClientCatalogPageRequestKind.Tools, Result = page }).NextCursor, "next cursor");
        Check.That(client.McpClientCatalogContinue(new McpClientCatalogContinueRequest { NextCursor = "c1", SeenCursors = ["c0"], PagesReturned = 1 }).Continue, "Rust refused to continue a fresh cursor");
        ExpectIshError(() => client.McpClientCatalogContinue(new McpClientCatalogContinueRequest { NextCursor = "c0", SeenCursors = ["c0"], PagesReturned = 1 }), "repeated pagination cursor", "repeated cursor");
        var serverError = El(client.McpServerError(new McpServerErrorRequest { Id = J("3"), Code = -32601, Message = "no such method" }).Extra);
        Check.That(serverError.GetProperty("error").GetProperty("code").GetInt32() == -32601 && serverError.GetProperty("id").GetInt32() == 3, "Rust did not build the MCP server error");
    }

    // OpsMutationChecks.cs:57
    [Test]
    public static void PortOpsAguiTimestampAndA2aDispatchStatus()
    {
        using var client = new IshClient();
        var validated = client.AguiEventValidate(new AguiEventValidateRequest { EventType = AguiEventValidateRequestEventType.Status, Data = J("""{"text":"ok"}"""), Timestamp = 123.5 });
        Check.Equal(123.5, validated.Timestamp, "AG-UI timestamp");
        using var router = client.A2aCreateHandle();
        router.EndpointRegister(new A2aEndpointRegisterRequest { Name = "worker" });
        var message = router.MessageCreate(new A2aMessageCreateRequest { Sender = "a", Recipient = "worker", Action = "ping", Payload = new { n = 1 } }).Message;
        var route = router.MessageRoute(new A2aMessageRouteRequest { Message = JsonSerializer.Deserialize<Dictionary<string, object?>>(Raw(message), IshJson.Options)! });
        Check.Equal(A2aMessageRouteResponseStatus.Dispatched, route.Status, "Rust routing status (the endpoint callback itself is host code)");
    }

    private static string ServeOnce(Func<HttpListenerRequest, string, string> respond, Action<string> client)
    {
        using var listener = new HttpListener();
        var probe = System.Net.Sockets.TcpListener.Create(0);
        probe.Start();
        var port = ((IPEndPoint)probe.LocalEndpoint).Port;
        probe.Stop();
        var prefix = $"http://127.0.0.1:{port}/";
        listener.Prefixes.Add(prefix);
        listener.Start();
        var served = Task.Run(() =>
        {
            var context = listener.GetContext();
            string body;
            using (var reader = new StreamReader(context.Request.InputStream, Encoding.UTF8)) body = reader.ReadToEnd();
            var bytes = Encoding.UTF8.GetBytes(respond(context.Request, body));
            context.Response.ContentType = "application/json";
            context.Response.OutputStream.Write(bytes, 0, bytes.Length);
            context.Response.Close();
        });
        client(prefix);
        served.Wait(TimeSpan.FromSeconds(5));
        listener.Stop();
        return prefix;
    }

    // OpsCoverageChecks.cs:381
    [Test]
    public static void PortOpsRemoteAgentPostsPromptWithBearerCredential()
    {
        using var client = new IshClient();
        string? body = null, auth = null;
        JsonElement result = default;
        ServeOnce((request, text) =>
        {
            body = text;
            auth = request.Headers["Authorization"];
            return """{"output":"remote says hi"}""";
        }, prefix => result = El(client.RemoteAgentRun(new RemoteAgentRunRequest { Url = prefix, ApiKey = "test-key", Timeout = 10, Prompt = "hello remote" }).Result));
        Check.Equal("remote says hi", result.GetProperty("output").GetString(), "remote agent response");
        Check.That(body is not null && body.Contains("hello remote"), "Rust did not post the prompt to /run");
        Check.Equal("Bearer test-key", auth, "bearer credential");
    }

    // OpsMutationChecks.cs:225
    [Test]
    public static void PortOpsModelDecideReturnsProviderAnswers()
    {
        using var client = new IshClient();
        ModelDecideResponse? result = null;
        ServeOnce((_, _) => """{"answers":[{"name":"verdict","choice":"yes","confidence":0.75}],"usage":{"input_tokens":11,"output_tokens":3}}""",
            prefix => result = client.ModelDecide(new ModelDecideRequest
            {
                Provider = "openai", Model = "test-model", BaseUrl = prefix.TrimEnd('/'), ApiKey = "key", Input = "question",
                Questions = [new ModelDecideRequestQuestionsItem { Type = ModelDecideRequestQuestionsItemType.Choice, Name = "verdict", Instructions = "pick", Choices = ["yes", "no"] }],
            }));
        Check.Equal("test-model", result!.Model, "decision model");
        Check.Equal("openai", result.Provider, "decision provider");
        Check.Equal(11L, result.InputTokens, "decision input tokens");
        Check.Equal("verdict", result.Answers[0].Name, "decision answer name");
        Check.Equal("yes", El(result.Answers[0].Answer).GetString(), "decision answer value");
    }

    // OpsMutationChecks.cs:256
    [Test]
    public static void PortOpsMcpTransportNotifyThenListTools()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        using var transport = client.McpTransportStartStdioHandle(new McpTransportStartStdioRequest { Command = StdioPeer(dir.Path, 0) });
        Check.That(transport.Notify(new McpTransportNotifyRequest { Method = "notifications/initialized" }).Sent, "notification was not sent");
        var tools = El(transport.Call(new McpTransportCallRequest { Action = McpTransportCallRequestAction.ListTools }).Extra).GetProperty("tools");
        Check.Equal("echo", tools[0].GetProperty("name").GetString(), "MCP tool after notify");
        Check.That(transport.Close().Closed, "transport was not closed");
    }
}
