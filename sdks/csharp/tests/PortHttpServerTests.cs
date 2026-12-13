using System.Net.Http.Headers;
using System.Net.Sockets;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Threading.Channels;
using static Ish.Harness.Tests.PortSupport;

namespace Ish.Harness.Tests;

/// <summary>Ports of the AgentHttpServer assertions of sdks/csharp/examples/Program.cs (httpServer, timeoutServer) onto the
/// generated AgentHttpServer (ish/Server.g.cs), a handle over the Rust HTTP server (ish_ffi_http_server_open), over real
/// sockets on port 0: pull streaming one item at a time, the producer error frame, 501 for a handler the adapter does not
/// register, approvals, the handler timeout, client disconnects, Rust's defaults and stop. See sdks/generator/TEST_PORT_LEDGER.md.</summary>
public static class PortHttpServerTests
{
    // The error a run raises to ask for approval: Rust's text, code approval_required and its details.
    private static ApprovalRequiredException Approval(string snapshotId, string reason, JsonElement action) =>
        new("Approval required: " + reason, new { snapshot_id = snapshotId, reason, action });

    private const string Token = "server-secret";

    private static HttpAgentAdapter Echo(Func<string, CancellationToken, IAsyncEnumerable<JsonNode?>>? stream = null,
        Func<string, CancellationToken, IAsyncEnumerable<JsonNode?>>? events = null) => new()
    {
        RunAsync = (prompt, _) => ValueTask.FromResult<JsonNode?>(new JsonObject { ["content"] = $"received:{prompt}" }),
        StreamAsync = stream,
        EventsAsync = events,
    };

    private static Task<(AgentHttpServer Server, Uri Address)> Start(IshClient client, HttpAgentAdapter agent, string? token = Token,
        long? maxBodyBytes = null, double? timeoutSeconds = null, string? webhookUrl = null, long? handlerTimeoutMs = null, string? publicBaseUrl = null) =>
        Task.FromResult(Started(new AgentHttpServer(client, agent, new HttpServerOptions
        {
            Port = 0, AuthToken = token, MaxBodyBytes = maxBodyBytes, RequestTimeoutSeconds = timeoutSeconds, WebhookUrl = webhookUrl,
            HandlerTimeoutMs = handlerTimeoutMs, PublicBaseUrl = publicBaseUrl,
        })));

    private static (AgentHttpServer Server, Uri Address) Started(AgentHttpServer server)
    {
        var started = server.Start();
        return (server, new Uri($"http://{started.Host}:{started.Port}/"));
    }

    private static HttpRequestMessage Request(HttpMethod method, Uri address, string path, string? body = null, string? accept = null, string? token = Token)
    {
        var request = new HttpRequestMessage(method, new Uri(address, path));
        if (token is not null) request.Headers.Authorization = new AuthenticationHeaderValue("Bearer", token);
        if (accept is not null) request.Headers.Accept.ParseAdd(accept);
        if (body is not null) request.Content = new StringContent(body, Encoding.UTF8, "application/json");
        return request;
    }

    /// <summary>Sends raw bytes and reads the whole response until the server closes (the request says Connection: close).</summary>
    private static async Task<string> Raw(Uri address, string request)
    {
        using var tcp = new TcpClient();
        await tcp.ConnectAsync(address.Host, address.Port);
        var stream = tcp.GetStream();
        await stream.WriteAsync(Encoding.ASCII.GetBytes(request));
        using var buffer = new MemoryStream();
        await stream.CopyToAsync(buffer);
        return Encoding.UTF8.GetString(buffer.ToArray());
    }

    private static async Task WaitFor(Func<bool> condition, string what)
    {
        for (var attempt = 0; attempt < 500 && !condition(); attempt++) await Task.Delay(10);
        Check.That(condition(), $"timed out waiting for {what}");
    }

    private static async IAsyncEnumerable<JsonNode?> Items(int count, int delayMs = 0)
    {
        for (var i = 0; i < count; i++)
        {
            if (delayMs > 0) await Task.Delay(delayMs);
            yield return new JsonObject { ["type"] = "delta", ["n"] = i };
        }
    }

    // examples/Program.cs:2531
    [Test]
    public static async Task PortHttpServerUsesTheRustRoutePlannerAuthAndHealth()
    {
        using var client = new IshClient();
        var (server, address) = await Start(client, Echo(stream: (_, _) => Items(1)));
        using var guard = server;
        using var http = new HttpClient();
        using var denied = await http.SendAsync(Request(HttpMethod.Get, address, "health", token: null));
        using var wrong = await http.SendAsync(Request(HttpMethod.Get, address, "health", token: "other"));
        using var health = await http.SendAsync(Request(HttpMethod.Get, address, "health"));
        using var run = await http.SendAsync(Request(HttpMethod.Post, address, "run", """{"prompt":"hello"}"""));
        using var stream = await http.SendAsync(Request(HttpMethod.Get, address, "stream?prompt=test", accept: "text/event-stream"));
        using var missing = await http.SendAsync(Request(HttpMethod.Get, address, "nowhere"));
        Check.Equal(401, (int)denied.StatusCode, "no token");
        Check.Equal(401, (int)wrong.StatusCode, "wrong token");
        Check.Equal(200, (int)health.StatusCode, "health");
        Check.That((await health.Content.ReadAsStringAsync()).Contains("ok", StringComparison.Ordinal), "health body");
        Check.Equal(200, (int)run.StatusCode, "run");
        Check.That((await run.Content.ReadAsStringAsync()).Contains("received:hello", StringComparison.Ordinal), "run body is the agent's result");
        Check.Equal(200, (int)stream.StatusCode, "stream");
        Check.That(stream.Content.Headers.ContentType?.MediaType == "text/event-stream", $"SSE content type {stream.Content.Headers.ContentType}");
        Check.That((await stream.Content.ReadAsStringAsync()).Contains("delta", StringComparison.Ordinal), "stream body carries the item");
        Check.Equal(404, (int)missing.StatusCode, "unknown route");
    }

    [Test]
    public static async Task PortHttpServerStreamsSseAndNdjsonFramedByRust()
    {
        using var client = new IshClient();
        var (server, address) = await Start(client, Echo(stream: (_, _) => Items(3)));
        using var guard = server;
        using var http = new HttpClient();
        var sse = await (await http.SendAsync(Request(HttpMethod.Get, address, "stream?prompt=p", accept: "text/event-stream"))).Content.ReadAsStringAsync();
        Check.Equal(3, sse.Split("\n\n", StringSplitOptions.RemoveEmptyEntries).Length, $"three SSE frames: {sse}");
        Check.That(sse.Contains("data:", StringComparison.Ordinal), "SSE data lines");
        using var nd = await http.SendAsync(Request(HttpMethod.Get, address, "stream?prompt=p&format=ndjson"));
        var lines = (await nd.Content.ReadAsStringAsync()).Split('\n', StringSplitOptions.RemoveEmptyEntries);
        Check.Equal(3, lines.Length, "three NDJSON lines");
        Check.Equal(2, J(lines[2]).GetProperty("n").GetInt32(), "NDJSON order");
        Check.That(nd.Content.Headers.ContentType?.MediaType?.Contains("ndjson", StringComparison.Ordinal) == true, $"NDJSON content type {nd.Content.Headers.ContentType}");
    }

    [Test]
    public static async Task PortHttpServerPullStreamingServesEveryItemInOrderAndEndsWhenTheProducerFinishes()
    {
        using var client = new IshClient();
        var calls = 0;
        // 200 items: Rust pulls them one stream_next at a time from the same producer.
        var (server, address) = await Start(client, Echo(stream: (_, _) => { calls++; return Items(200); }));
        using var guard = server;
        using var http = new HttpClient();
        var body = await (await http.SendAsync(Request(HttpMethod.Get, address, "stream?prompt=p&format=ndjson"))).Content.ReadAsStringAsync();
        var lines = body.Split('\n', StringSplitOptions.RemoveEmptyEntries);
        Check.Equal(200, lines.Length, "every item reached the client exactly once");
        for (var i = 0; i < lines.Length; i++) Check.Equal(i, J(lines[i]).GetProperty("n").GetInt32(), $"item {i} is in order");
        Check.Equal(1, calls, "one producer serves the whole request");
    }

    [Test]
    public static async Task PortHttpServerPushAdapterBridgesThroughAChannelAndFlushesItemsAsTheyArrive()
    {
        using var client = new IshClient();
        var channel = Channel.CreateUnbounded<JsonNode>();
        var (server, address) = await Start(client, Echo(stream: (_, token) => channel.Reader.ReadAllAsync(token)));
        using var guard = server;
        using var http = new HttpClient();
        using var response = await http.SendAsync(Request(HttpMethod.Get, address, "stream?prompt=p&format=ndjson"), HttpCompletionOption.ResponseHeadersRead);
        using var reader = new StreamReader(await response.Content.ReadAsStreamAsync());
        // The sink path: the first frame is on the wire while the producer is still open (the stream has not ended).
        await channel.Writer.WriteAsync(new JsonObject { ["n"] = 1 });
        var first = await reader.ReadLineAsync().WaitAsync(TimeSpan.FromSeconds(10));
        Check.Equal(1, J(first!).GetProperty("n").GetInt32(), "first frame delivered before the stream ended");
        await channel.Writer.WriteAsync(new JsonObject { ["n"] = 2 });
        var second = await reader.ReadLineAsync().WaitAsync(TimeSpan.FromSeconds(10));
        Check.Equal(2, J(second!).GetProperty("n").GetInt32(), "second frame");
        channel.Writer.Complete();
        Check.That(await reader.ReadLineAsync().WaitAsync(TimeSpan.FromSeconds(10)) is null, "the response ends when the producer completes");
    }

    [Test]
    public static async Task PortHttpServerEventsRouteStreamsBusEventsAsSse()
    {
        using var client = new IshClient();
        string? seenTopic = null;
        var (server, address) = await Start(client, Echo(events: (topic, _) => { seenTopic = topic; return Items(2); }));
        using var guard = server;
        using var http = new HttpClient();
        var body = await (await http.SendAsync(Request(HttpMethod.Get, address, "events?topic=watch"))).Content.ReadAsStringAsync();
        Check.Equal("watch", seenTopic, "the topic Rust routed");
        Check.Equal(2, body.Split("\n\n", StringSplitOptions.RemoveEmptyEntries).Length, $"two event frames: {body}");
    }

    [Test]
    public static async Task PortHttpServerHandlerTheAdapterDoesNotRegisterIsRusts501()
    {
        using var client = new IshClient();
        var (server, address) = await Start(client, Echo());
        using var guard = server;
        using var http = new HttpClient();
        foreach (var path in new[] { "stream?prompt=p", "v1/approvals/snap-1" })
        {
            using var response = await http.SendAsync(Request(HttpMethod.Get, address, path));
            Check.Equal(501, (int)response.StatusCode, $"{path} has no registered handler");
        }
        // Without EventsAsync, GET /events is Rust's empty event stream in every SDK (Python 0.1.2's answer).
        using var events = await http.SendAsync(Request(HttpMethod.Get, address, "events?topic=t"));
        Check.Equal(200, (int)events.StatusCode, "events without a source");
        Check.Equal("text/event-stream", events.Content.Headers.ContentType?.MediaType, "events content type");
        Check.Equal("", await events.Content.ReadAsStringAsync(), "an empty event stream");
        using var resume = await http.SendAsync(Request(HttpMethod.Post, address, "resume/snap-1", """{"approved":true}"""));
        Check.Equal(501, (int)resume.StatusCode, "resume has no registered handler");
    }

    [Test]
    public static async Task PortHttpServerApprovalRequiredIs202AndNotifiesTheHook()
    {
        using var client = new IshClient();
        var notified = new TaskCompletionSource<(string Id, string Reason)>();
        var agent = new HttpAgentAdapter
        {
            RunAsync = (_, _) => throw Approval("snap-7", "needs a human", J("""{"tool":"deploy"}""")),
            OnApprovalRequiredAsync = (approval, _) =>
            {
                notified.TrySetResult((approval.SnapshotId ?? "", approval.Reason + ":" + approval.Action!.Value.GetProperty("tool").GetString()));
                return ValueTask.CompletedTask;
            },
        };
        var (server, address) = await Start(client, agent, token: null, publicBaseUrl: "https://agent.example.com");
        using var guard = server;
        using var http = new HttpClient();
        using var response = await http.SendAsync(Request(HttpMethod.Post, address, "run", """{"prompt":"deploy"}""", token: null));
        var body = J(await response.Content.ReadAsStringAsync());
        Check.Equal(202, (int)response.StatusCode, "approval required status");
        Check.That(body.ToString().Contains("snap-7", StringComparison.Ordinal), $"the snapshot id is in the plan: {body}");
        Check.That(body.ToString().Contains("https://agent.example.com", StringComparison.Ordinal), $"Rust built the resume URL from the public base URL: {body}");
        Check.Equal(("snap-7", "needs a human:deploy"), await notified.Task.WaitAsync(TimeSpan.FromSeconds(5)), "on_approval_required notification");
    }

    [Test]
    public static async Task PortHttpServerApprovalWebhookToAPrivateTargetIsRejectedByRustAs500()
    {
        using var client = new IshClient();
        var agent = new HttpAgentAdapter
        {
            RunAsync = (_, _) => throw Approval("snap-8", "needs a human", J("{}")),
        };
        var (server, address) = await Start(client, agent, token: null, webhookUrl: "http://127.0.0.1:9/hook");
        using var guard = server;
        using var http = new HttpClient();
        using var response = await http.SendAsync(Request(HttpMethod.Post, address, "run", """{"prompt":"x"}""", token: null));
        Check.Equal(500, (int)response.StatusCode, "Rust refuses a private webhook target and answers 500");
    }

    [Test]
    public static async Task PortHttpServerApprovalLookupAndResumeServeTheAdapterAnswers()
    {
        using var client = new IshClient();
        (string Id, bool Approved, string? Feedback)? resumed = null;
        var agent = Echo() ;
        var wired = new HttpAgentAdapter
        {
            RunAsync = agent.RunAsync,
            LookupApprovalAsync = (id, _) => ValueTask.FromResult<JsonNode?>(new JsonObject { ["snapshot_id"] = id, ["status"] = "pending" }),
            ResumeAsync = (id, approved, feedback, _) =>
            {
                resumed = (id, approved, feedback?.ToJsonString());
                return ValueTask.FromResult<JsonNode?>(new JsonObject { ["resumed"] = id });
            },
        };
        var (server, address) = await Start(client, wired, token: null);
        using var guard = server;
        using var http = new HttpClient();
        var lookup = J(await (await http.SendAsync(Request(HttpMethod.Get, address, "v1/approvals/snap-1", token: null))).Content.ReadAsStringAsync());
        Check.Equal("pending", lookup.GetProperty("status").GetString(), "lookup answer");
        using var resume = await http.SendAsync(Request(HttpMethod.Post, address, "resume/snap-2", """{"approved":false,"feedback":{"why":"no"}}""", token: null));
        Check.Equal(200, (int)resume.StatusCode, "resume status");
        Check.Equal(("snap-2", false, """{"why":"no"}"""), resumed ?? throw new CheckFailed("resume handler not called"), "resume arguments Rust routed");
    }

    [Test]
    public static async Task PortHttpServerFailingHandlerIsARust500NotACrash()
    {
        using var client = new IshClient();
        var agent = new HttpAgentAdapter { RunAsync = (_, _) => throw new InvalidOperationException("model unavailable") };
        var (server, address) = await Start(client, agent, token: null);
        using var guard = server;
        using var http = new HttpClient();
        using var response = await http.SendAsync(Request(HttpMethod.Post, address, "run", """{"prompt":"x"}""", token: null));
        Check.Equal(500, (int)response.StatusCode, "a failing run handler");
        Check.That((await response.Content.ReadAsStringAsync()).Contains("model unavailable", StringComparison.Ordinal), "Rust reports the handler's message");
        using var health = await http.SendAsync(Request(HttpMethod.Get, address, "health", token: null));
        Check.Equal(200, (int)health.StatusCode, "the server still serves");
    }

    [Test]
    public static async Task PortHttpServerBodyOverTheLimitIs413AfterAuth()
    {
        using var client = new IshClient();
        var (server, address) = await Start(client, Echo(), maxBodyBytes: 32);
        using var guard = server;
        using var http = new HttpClient();
        var big = $$"""{"prompt":"{{new string('x', 200)}}"}""";
        using var tooLarge = await http.SendAsync(Request(HttpMethod.Post, address, "run", big));
        Check.Equal(413, (int)tooLarge.StatusCode, "declared Content-Length over the limit");
        using var unauthenticated = await http.SendAsync(Request(HttpMethod.Post, address, "run", big, token: null));
        Check.Equal(401, (int)unauthenticated.StatusCode, "auth is checked before the body limit");
        var chunked = await Raw(address, $"POST /run HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {Token}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{big.Length:x}\r\n{big}\r\n0\r\n\r\n");
        Check.That(chunked.StartsWith("HTTP/1.1 413", StringComparison.Ordinal), $"a chunked body over the limit: {chunked.Split("\r\n")[0]}");
        using var small = await http.SendAsync(Request(HttpMethod.Post, address, "run", """{"prompt":"ok"}"""));
        Check.Equal(200, (int)small.StatusCode, "a body within the limit");
    }

    [Test]
    public static async Task PortHttpServerApprovalWithoutSnapshotIdIsRusts500()
    {
        using var client = new IshClient();
        var agent = new HttpAgentAdapter
        {
            RunAsync = (prompt, _) => prompt == "result"
                ? ValueTask.FromResult<JsonNode?>(new JsonObject { ["approval_required"] = new JsonObject { ["reason"] = "needs review", ["action"] = new JsonObject { ["tool"] = "t" } } })
                : throw Approval("", "needs review", J("{}")),
        };
        var (server, address) = await Start(client, agent, token: null);
        using var guard = server;
        foreach (var prompt in new[] { "result", "thrown" })
        {
            var response = await Raw(address, $"POST /run HTTP/1.1\r\nHost: x\r\nContent-Length: {13 + prompt.Length}\r\nConnection: close\r\n\r\n{{\"prompt\":\"{prompt}\"}}");
            Check.That(response.StartsWith("HTTP/1.1 500", StringComparison.Ordinal) && response.EndsWith("""{"error":"approval request is missing snapshot_id"}""", StringComparison.Ordinal),
                $"{prompt}: {response}");
        }
    }

    [Test]
    public static async Task PortHttpServerStreamProducerErrorIsRustsErrorFrame()
    {
        using var client = new IshClient();
        static async IAsyncEnumerable<JsonNode?> Failing()
        {
            yield return new JsonObject { ["n"] = 1 };
            await Task.Yield();
            throw new InvalidOperationException("producer failed");
        }
        var (server, address) = await Start(client, Echo(stream: (_, _) => Failing()));
        using var guard = server;
        var response = await Raw(address, $"GET /stream?prompt=p HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {Token}\r\nConnection: close\r\n\r\n");
        Check.That(response.EndsWith("\r\n\r\ndata: {\"n\":1}\n\nevent: error\ndata: {\"error\":\"producer failed\"}\n\n", StringComparison.Ordinal), response);
    }

    [Test]
    public static async Task PortHttpServerHandlerTimeoutCancelsTheRunAndIsRusts504()
    {
        using var client = new IshClient();
        var observed = new TaskCompletionSource<bool>();
        var agent = new HttpAgentAdapter
        {
            RunAsync = async (prompt, token) =>
            {
                if (prompt != "slow") return new JsonObject { ["content"] = "fast:" + prompt };
                try { await Task.Delay(Timeout.Infinite, token); }
                catch (OperationCanceledException) { observed.TrySetResult(true); throw; }
                return null;
            },
        };
        var (server, address) = await Start(client, agent, token: null, handlerTimeoutMs: 300);
        using var guard = server;
        Check.Equal(300L, server.Settings.HandlerTimeoutMs, "the resolved handler timeout");
        static string Post(string prompt) => $"POST /run HTTP/1.1\r\nHost: x\r\nContent-Length: {13 + prompt.Length}\r\nConnection: close\r\n\r\n{{\"prompt\":\"{prompt}\"}}";
        var slow = await Raw(address, Post("slow"));
        Check.That(slow.StartsWith("HTTP/1.1 504", StringComparison.Ordinal) && slow.EndsWith("""{"error":"Request handler timed out"}""", StringComparison.Ordinal), slow);
        Check.That(observed.Task.Wait(TimeSpan.FromSeconds(5)), "the run's CancellationToken is cancelled when the timeout elapses");
        var fast = await Raw(address, Post("quick"));
        Check.That(fast.StartsWith("HTTP/1.1 200", StringComparison.Ordinal) && fast.Contains("fast:quick", StringComparison.Ordinal), $"the server keeps serving: {fast}");
    }

    [Test]
    public static async Task PortHttpServerClientDisconnectCancelsTheRunningHandler()
    {
        using var client = new IshClient();
        var cancelled = new TaskCompletionSource<bool>();
        var agent = new HttpAgentAdapter
        {
            RunAsync = async (_, token) =>
            {
                try { await Task.Delay(Timeout.Infinite, token); }
                catch (OperationCanceledException) { cancelled.TrySetResult(true); throw; }
                return null;
            },
        };
        var (server, address) = await Start(client, agent, token: null);
        using var guard = server;
        using (var tcp = new TcpClient())
        {
            await tcp.ConnectAsync(address.Host, address.Port);
            await tcp.GetStream().WriteAsync(Encoding.ASCII.GetBytes("POST /run HTTP/1.1\r\nHost: x\r\nContent-Length: 17\r\nConnection: close\r\n\r\n{\"prompt\":\"slow\"}"));
            await Task.Delay(200);
        }
        Check.That(cancelled.Task.Wait(TimeSpan.FromSeconds(5)), "Rust cancels the handler of a client that left");
    }

    [Test]
    public static async Task PortHttpServerForwardsRepeatedHeadersUnjoinedAndRustUsesTheFirst()
    {
        using var client = new IshClient();
        var (server, address) = await Start(client, Echo());
        using var guard = server;
        string Request(string first, string second) =>
            $"POST /run HTTP/1.1\r\nHost: x\r\nAuthorization: {first}\r\nAuthorization: {second}\r\nContent-Length: 15\r\nConnection: close\r\n\r\n" + """{"prompt":"ok"}""";
        var wrongFirst = await Raw(address, Request("Bearer wrong", $"Bearer {Token}"));
        Check.That(wrongFirst.StartsWith("HTTP/1.1 401", StringComparison.Ordinal), $"the first Authorization wins: {wrongFirst.Split("\r\n")[0]}");
        var rightFirst = await Raw(address, Request($"Bearer {Token}", "Bearer wrong"));
        Check.That(rightFirst.StartsWith("HTTP/1.1 200", StringComparison.Ordinal), $"the first Authorization wins: {rightFirst.Split("\r\n")[0]}");
    }

    [Test]
    public static async Task PortHttpServerBodyThatIsNotUtf8IsRusts400()
    {
        using var client = new IshClient();
        var (server, address) = await Start(client, Echo(), token: null);
        using var guard = server;
        using var tcp = new TcpClient();
        await tcp.ConnectAsync(address.Host, address.Port);
        var stream = tcp.GetStream();
        await stream.WriteAsync(Encoding.ASCII.GetBytes("POST /run HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\nConnection: close\r\n\r\n"));
        await stream.WriteAsync(new byte[] { 0xFF, 0xFE });
        using var buffer = new MemoryStream();
        await stream.CopyToAsync(buffer);
        var text = Encoding.UTF8.GetString(buffer.ToArray());
        Check.That(text.StartsWith("HTTP/1.1 400", StringComparison.Ordinal), $"invalid UTF-8: {text.Split("\r\n")[0]}");
    }

    // examples/Program.cs:2593 (framing); the timeout half is the transport_error path.
    [Test]
    public static async Task PortHttpServerRejectsUnsupportedOrConflictingRequestFraming()
    {
        using var client = new IshClient();
        var (server, address) = await Start(client, new HttpAgentAdapter { RunAsync = (_, _) => throw new InvalidOperationException("framing reached the agent") },
            token: null, timeoutSeconds: 0.2);
        using var guard = server;
        var response = await Raw(address, $"POST /run HTTP/1.1\r\nHost: {address.Host}:{address.Port}\r\nTransfer-Encoding: gzip, chunked\r\nConnection: close\r\n\r\n0\r\n\r\n");
        Check.That(response.StartsWith("HTTP/1.1 400", StringComparison.Ordinal), $"unsupported framing: {response.Split("\r\n")[0]}");
    }

    [Test]
    public static async Task PortHttpServerSlowBodyIsRustsTimeoutResponse()
    {
        using var client = new IshClient();
        var (server, address) = await Start(client, new HttpAgentAdapter { RunAsync = (_, _) => throw new InvalidOperationException("timed out request reached the agent") },
            token: null, timeoutSeconds: 0.2);
        using var guard = server;
        using var tcp = new TcpClient();
        await tcp.ConnectAsync(address.Host, address.Port);
        var stream = tcp.GetStream();
        // Content-Length promises 50 bytes and none are sent.
        await stream.WriteAsync(Encoding.ASCII.GetBytes($"POST /run HTTP/1.1\r\nHost: {address.Host}\r\nContent-Length: 50\r\nConnection: close\r\n\r\n"));
        using var buffer = new MemoryStream();
        await stream.CopyToAsync(buffer).WaitAsync(TimeSpan.FromSeconds(10));
        var text = Encoding.UTF8.GetString(buffer.ToArray());
        Check.That(text.StartsWith("HTTP/1.1 408", StringComparison.Ordinal), $"Rust's timeout response: {text.Split("\r\n")[0]}");
    }

    [Test]
    public static void PortHttpServerDefaultsAndStopComeFromRust()
    {
        using var client = new IshClient();
        var policy = client.ServerValidateBind(new ServerValidateBindRequest());
        using var defaults = new AgentHttpServer(client, Echo());
        Check.Equal("127.0.0.1", defaults.Settings.Host, "default host is Rust's");
        Check.Equal(8000L, defaults.Settings.Port, "default port is Rust's");
        Check.Equal(policy.MaxBodyBytes, defaults.Settings.MaxBodyBytes, "default body limit is Rust's");
        Check.Equal(policy.RequestTimeoutSeconds, defaults.Settings.RequestTimeoutSeconds, "default request timeout is Rust's");
        Check.That(!defaults.Address().Listening, "nothing listens before Start");
        using var limited = new AgentHttpServer(client, Echo(), new HttpServerOptions { MaxBodyBytes = 10 });
        Check.Equal(10L, limited.Settings.MaxBodyBytes, "an explicit limit wins");
        ExpectIshError(() => new AgentHttpServer(client, Echo(), new HttpServerOptions { Host = "0.0.0.0" }).Dispose(), "", "Rust refuses a public bind without an auth token");
        using var authed = new AgentHttpServer(client, Echo(), new HttpServerOptions { Host = "0.0.0.0", AuthToken = "t" });
        ExpectIshError(() => new AgentHttpServer(client, new HttpAgentAdapter()).Dispose(), "", "Rust refuses a server without a run handler");
        using var running = new AgentHttpServer(client, Echo(), new HttpServerOptions { Port = 0 });
        var started = running.Start();
        Check.That(started.Listening && started.Port > 0 && started.Url == $"http://127.0.0.1:{started.Port}", $"started on a free port: {started.Url}");
        Check.Equal(started.Port, running.Address().Port, "Address reports the bound port");
        Check.That(running.Stop().Stopped, "stopped");
        Check.That(running.Stop().Stopped, "stopping again is idempotent");
    }

    // examples/Program.cs:2540 (disconnect observed by the stream callback)
    [Test]
    public static async Task PortHttpServerStreamProducerIsCancelledWhenTheClientLeaves()
    {
        using var client = new IshClient();
        var cancelled = false;
        var (server, address) = await Start(client, Echo(stream: (prompt, token) => Disconnecting(token, () => cancelled = true)));
        using var guard = server;
        using (var tcp = new TcpClient())
        {
            await tcp.ConnectAsync(address.Host, address.Port);
            var stream = tcp.GetStream();
            await stream.WriteAsync(Encoding.ASCII.GetBytes($"GET /stream?prompt=disconnect HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {Token}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n"));
            // Leave only once the first frame is on the wire, so the producer is running (and blocked) when the client goes.
            var seen = new StringBuilder();
            var chunk = new byte[4096];
            while (!seen.ToString().Contains("first", StringComparison.Ordinal))
                seen.Append(Encoding.UTF8.GetString(chunk, 0, await stream.ReadAsync(chunk).AsTask().WaitAsync(TimeSpan.FromSeconds(10))));
            // Leave with a reset: a graceful close is only noticed when the server next writes.
            tcp.LingerState = new LingerOption(true, 0);
        }
        await WaitFor(() => cancelled, "the stream producer to observe the client leaving");
    }

    [Test]
    public static async Task PortHttpServerEventProducerIsCancelledWhenTheClientLeavesAHeavyStream()
    {
        using var client = new IshClient();
        var cancelled = false;
        var (server, address) = await Start(client, Echo(events: (topic, token) => Endless(topic, token, () => cancelled = true)));
        using var guard = server;
        using (var tcp = new TcpClient())
        {
            await tcp.ConnectAsync(address.Host, address.Port);
            var stream = tcp.GetStream();
            await stream.WriteAsync(Encoding.ASCII.GetBytes($"GET /events?topic=watch HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {Token}\r\nConnection: close\r\n\r\n"));
            await stream.ReadAtLeastAsync(new byte[300_000], 200_000); // frames are on the wire: the producer is running
        }
        await WaitFor(() => cancelled, "the event producer to observe the client leaving");
    }

    private static async IAsyncEnumerable<JsonNode?> Disconnecting(
        [System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken token, Action onCancelled)
    {
        yield return new JsonObject { ["type"] = "delta", ["text"] = "first" };
        try { await Task.Delay(Timeout.Infinite, token); }
        finally { if (token.IsCancellationRequested) onCancelled(); }
    }

    private static async IAsyncEnumerable<JsonNode?> Endless(string topic,
        [System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken token, Action onCancelled)
    {
        try
        {
            while (true)
            {
                token.ThrowIfCancellationRequested();
                yield return new JsonObject { ["topic"] = topic, ["payload"] = new string('x', 131_072) };
                await Task.Yield();
            }
        }
        finally { if (token.IsCancellationRequested) onCancelled(); }
    }

    [Test]
    public static async Task PortHttpServerServesSynchronousAdapterCallbacks()
    {
        using var client = new IshClient();
        (string Id, bool Approved)? resumed = null;
        var agent = new HttpAgentAdapter
        {
            Run = (prompt, _) => new JsonObject { ["content"] = $"sync:{prompt}" },
            Stream = (prompt, _) => [new JsonObject { ["delta"] = prompt }],
            Events = (topic, _) => [new JsonObject { ["topic"] = topic }],
            LookupApproval = (id, _) => new JsonObject { ["snapshot_id"] = id, ["status"] = "pending" },
            Resume = (id, approved, _, _) => { resumed = (id, approved); return new JsonObject { ["resumed"] = id }; },
        };
        var (server, address) = await Start(client, agent);
        using var guard = server;
        using var http = new HttpClient();
        using var run = await http.SendAsync(Request(HttpMethod.Post, address, "run", """{"prompt":"hello"}"""));
        Check.That((await run.Content.ReadAsStringAsync()).Contains("sync:hello", StringComparison.Ordinal), "the synchronous Run answered");
        using var stream = await http.SendAsync(Request(HttpMethod.Get, address, "stream?prompt=item", accept: "text/event-stream"));
        Check.That((await stream.Content.ReadAsStringAsync()).Contains("item", StringComparison.Ordinal), "the synchronous Stream produced the item");
        using var events = await http.SendAsync(Request(HttpMethod.Get, address, "events?topic=news"));
        Check.That((await events.Content.ReadAsStringAsync()).Contains("news", StringComparison.Ordinal), "the synchronous Events produced the item");
        var lookup = J(await (await http.SendAsync(Request(HttpMethod.Get, address, "v1/approvals/snap-1"))).Content.ReadAsStringAsync());
        Check.Equal("pending", lookup.GetProperty("status").GetString(), "the synchronous LookupApproval answered");
        using var resume = await http.SendAsync(Request(HttpMethod.Post, address, "resume/snap-1", """{"approved":true}"""));
        Check.Equal(("snap-1", true), resumed, "the synchronous Resume ran");
    }
}
