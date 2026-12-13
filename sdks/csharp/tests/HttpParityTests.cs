using System.Diagnostics;
using System.Net.Sockets;
using System.Text;
using System.Text.Json.Nodes;

namespace Ish.Harness.Tests;

/// <summary>The agent HTTP server behaviours Rust owns for every SDK: admission from the request head before any body byte is
/// read, the default handler deadline, the events keepalive and a resumed run that needs approval.</summary>
public static class HttpParityTests
{
    private static HttpAgentAdapter Agent(Func<string, CancellationToken, IAsyncEnumerable<JsonNode?>>? events = null) => new()
    {
        RunAsync = (_, _) => throw new InvalidOperationException("an unadmitted request reached the handler"),
        EventsAsync = events,
        LookupApprovalAsync = async (_, token) =>
        {
            await Task.Delay(Timeout.Infinite, token);
            return null;
        },
        ResumeAsync = (_, _, _, _) => throw new ApprovalRequiredException("Approval required: again", new { snapshot_id = "s2", reason = "again", action = new { } }),
    };

    // The status line the server answers to a request head alone (no body byte is ever sent), and how long it took.
    private static async Task<(string Status, TimeSpan Elapsed)> Head(Uri address, string head)
    {
        using var tcp = new TcpClient();
        await tcp.ConnectAsync(address.Host, address.Port);
        var stream = tcp.GetStream();
        var clock = Stopwatch.StartNew();
        await stream.WriteAsync(Encoding.ASCII.GetBytes(head));
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(3));
        var buffer = new byte[256];
        var read = await stream.ReadAsync(buffer, timeout.Token);
        var text = Encoding.ASCII.GetString(buffer, 0, read);
        return (text.Split("\r\n")[0], clock.Elapsed);
    }

    [Test]
    public static async Task UnauthenticatedHugeBodyIsRefusedBeforeTheBodyIsSent()
    {
        using var client = new IshClient();
        using var server = new AgentHttpServer(client, Agent(), new HttpServerOptions { Port = 0, AuthToken = "s3cret", MaxBodyBytes = 1024 });
        var address = new Uri(server.Start().Url + "/");
        var (status, elapsed) = await Head(address, "POST /run HTTP/1.1\r\nHost: x\r\nContent-Length: 104857600\r\n\r\n");
        Check.That(status.StartsWith("HTTP/1.1 401") && elapsed < TimeSpan.FromSeconds(2), $"want 401 at once, got {status} after {elapsed}");
        (status, _) = await Head(address, "POST /run HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer s3cret\r\nContent-Length: 104857600\r\n\r\n");
        Check.That(status.StartsWith("HTTP/1.1 413"), $"an authenticated oversize declaration: {status}");
        (status, _) = await Head(address, "POST /elsewhere HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer s3cret\r\nContent-Length: 10\r\n\r\n");
        Check.That(status.StartsWith("HTTP/1.1 404"), $"an unknown path: {status}");
    }

    [Test]
    public static void TheDefaultHandlerDeadlineIsTheRequestTimeout()
    {
        using var client = new IshClient();
        using var server = new AgentHttpServer(client, Agent());
        Check.Equal(15000L, server.Settings.HandlerDeadlineMs, "the default handler deadline is the request timeout");
        Check.Equal(0L, server.Settings.HandlerTimeoutMs, "no hard handler timeout by default");
        using var hard = new AgentHttpServer(client, Agent(), new HttpServerOptions { HandlerTimeoutMs = 2000 });
        Check.Equal(0L, hard.Settings.HandlerDeadlineMs, "an explicit handler timeout replaces the default deadline");
        Check.Equal(2000L, hard.Settings.HandlerTimeoutMs, "the explicit handler timeout");
    }

    [Test]
    public static async Task DeadlineKeepaliveAndResumeApprovalComeFromRust()
    {
        using var client = new IshClient();
        static async IAsyncEnumerable<JsonNode?> Idle([System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken token)
        {
            await Task.Delay(Timeout.Infinite, token);
            yield break;
        }
        using var server = new AgentHttpServer(client, Agent((_, token) => Idle(token)),
            new HttpServerOptions { Port = 0, RequestTimeoutSeconds = 0.3, KeepaliveSeconds = 0.2 });
        var address = new Uri(server.Start().Url + "/");
        using var http = new HttpClient();
        using var lookup = await http.GetAsync(new Uri(address, "v1/approvals/s1"));
        Check.Equal("""{"error":"context deadline exceeded"}""", await lookup.Content.ReadAsStringAsync(), "lookup past its deadline");
        using var resume = await http.PostAsync(new Uri(address, "resume/s1"), new StringContent("{}"));
        Check.Equal(202, (int)resume.StatusCode, "a resumed run that needs approval again");
        using var events = await http.GetAsync(new Uri(address, "events"), HttpCompletionOption.ResponseHeadersRead);
        using var reader = new StreamReader(await events.Content.ReadAsStreamAsync());
        using var wait = new CancellationTokenSource(TimeSpan.FromSeconds(3));
        Check.Equal(": keepalive", await reader.ReadLineAsync(wait.Token), "Rust writes the keepalive of an idle feed");
    }

    [Test]
    public static async Task StreamSseYieldsRustStreamEventFrames()
    {
        using var client = new IshClient();
        var agent = new Agent(client, new AgentRequest
        {
            ModelProvider = JsonModels.JsonAsync((_, _) => ValueTask.FromResult<object?>(PortSupport.MockFinal("done"))),
        });
        var frames = new List<string>();
        await foreach (var frame in agent.StreamSseAsync("hi")) frames.Add(frame);
        Check.That(frames.Count > 0, "frames");
        foreach (var frame in frames)
        {
            var lines = frame.Split('\n');
            var payload = JsonNode.Parse(lines[1]["data: ".Length..])!;
            Check.Equal("event: " + (string)payload["event"]!, lines[0], "event name matches the payload");
            Check.That(payload.AsObject().ContainsKey("data"), frame);
        }
    }
}
