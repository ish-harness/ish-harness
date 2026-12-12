using System.Text.Json;
using System.Text.Json.Nodes;

namespace Ish.Harness.Tests;

/// <summary>Behaviour fixed after the swap review: stream-handler failures, forward-compatible responses, the handler-timeout
/// conversion, the MCP stdio loop, a retryable fleet close and disposal order.</summary>
public static class ReviewFixesTests
{
    private static object? Final(string content) => new Dictionary<string, object?>
    {
        ["content"] = content, ["tool_calls"] = Array.Empty<object>(), ["prompt_tokens"] = 1, ["completion_tokens"] = 1,
    };

    // A stream handler that throws closes Rust's stream with its failure, and Rust ends the run with stream_handler_failed.
    [Test]
    public static void StreamHandlerThatThrowsEndsTheRunWithStreamHandlerFailed()
    {
        using var client = new IshClient();
        var error = Check.Throws<IshException>(() => client.Stream(
            new AgentRunRequest { AgentName = "cs-stream-fail", UserPrompt = "hi", ModelCallbackAsync = (_, _) => ValueTask.FromResult(Final("done")) },
            _ => throw new InvalidOperationException("on_event exploded")), "a throwing stream handler fails the run");
        Check.Equal("stream_handler_failed", error.Code, "error code");
        Check.That(error.Message.Contains("on_event exploded"), $"message: {error.Message}");
        Check.That(error.InnerException is InvalidOperationException, "the handler's exception is the cause");
    }

    // The ABI check accepts newer minors, so a newer Rust may add response members: responses decode, requests stay strict.
    [Test]
    public static void ResponsesIgnoreMembersANewerRustAdds()
    {
        var response = JsonSerializer.Deserialize<A2aCreateResponse>("""{"handle":"a2a_1","added_in_a_newer_minor":{"x":1}}""", IshJson.Options);
        Check.Equal("a2a_1", response!.Handle, "handle");
        // A response whose operation name contains "request" is still a response.
        var validated = JsonSerializer.Deserialize<ServerValidateRequestResponse>("""{"allowed":true,"status":200,"new_member":1}""", IshJson.Options);
        Check.Equal(true, validated!.Allowed, "allowed");
        Check.Throws<JsonException>(() => JsonSerializer.Deserialize<A2aClearRequest>("""{"handle":"a2a_1","bogus":1}""", IshJson.Options),
            "requests keep refusing unknown members");
    }

    private static HttpAgentAdapter Adapter() => new() { RunAsync = (_, _) => ValueTask.FromResult<JsonNode?>(null) };

    // The handler timeout is Rust's integer milliseconds in every SDK: negatives are rejected by Rust, 1 ms stays 1 ms (never 0, disabled).
    [Test]
    public static void HandlerTimeoutIsRustsAndRustRejectsNegatives()
    {
        using var client = new IshClient();
        Check.Throws<IshException>(() => new AgentHttpServer(client, Adapter(), new HttpServerOptions { HandlerTimeoutMs = -1 }).Dispose(),
            "a negative handler timeout must be rejected by Rust");
        using var tiny = new AgentHttpServer(client, Adapter(), new HttpServerOptions { HandlerTimeoutMs = 1 });
        Check.Equal(1L, tiny.Settings.HandlerTimeoutMs, "a 1 ms timeout is kept");
    }

    // Rust's stdio loop skips blank lines, answers a malformed one with its parse error and keeps serving.
    [Test]
    public static void McpStdioSkipsBlankLinesOverTextAndStreams()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        const string input = "\n\r\n{bad\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\r\n";
        using var text = new StringWriter();
        Check.Equal(2L, server.ServeStdio(new StringReader(input), text), "messages handled");
        var lines = text.ToString().TrimEnd().Split('\n');
        Check.That(lines.Length == 2 && lines[0].Contains("-32700") && lines[1].Contains("\"id\":1"), $"text: {text}");

        using var output = new MemoryStream();
        server.ServeStdioAsync(new MemoryStream(System.Text.Encoding.UTF8.GetBytes(input)), output).GetAwaiter().GetResult();
        var streamed = System.Text.Encoding.UTF8.GetString(output.ToArray()).TrimEnd().Split('\n');
        Check.That(streamed.Length == 2 && streamed[0].Contains("-32700") && streamed[1].Contains("\"id\":1"), $"stream: {string.Join("|", streamed)}");
    }

    private sealed class IdleReader : TextReader
    {
        public override async ValueTask<int> ReadAsync(Memory<char> buffer, CancellationToken cancellationToken = default)
        {
            await Task.Delay(Timeout.Infinite, cancellationToken);
            return 0;
        }
    }

    // Cancelling the token stops a server that is waiting for input (the blocking ReadLine could not be cancelled).
    [Test]
    public static void CancellingStopsAnIdleStdioServer()
    {
        using var client = new IshClient();
        var server = new McpServer(client);
        using var source = new CancellationTokenSource(TimeSpan.FromMilliseconds(200));
        var watch = System.Diagnostics.Stopwatch.StartNew();
        Check.Throws<CancelledException>(() => server.ServeStdioAsync(new IdleReader(), new StringWriter(), source.Token).GetAwaiter().GetResult(),
            "an idle server stops when cancelled");
        Check.That(watch.Elapsed < TimeSpan.FromSeconds(5), $"cancellation took {watch.Elapsed}");
    }

    // A failed close leaves the fleet open: Close is retried instead of becoming a silent no-op, and Dispose does not throw
    // when the client was disposed first.
    [Test]
    public static void FleetCloseIsRetryableAndDisposeSurvivesTheClient()
    {
        var client = new IshClient();
        var fleet = new AsyncDelegationFleet(client, new Dictionary<string, Func<CancellationToken, string, ValueTask<string>>>
        {
            ["worker"] = (_, _) => ValueTask.FromResult("ok"),
        });
        client.CloseHandle(fleet.Handle); // the native fleet is gone behind the wrapper's back
        Check.Throws<IshException>(fleet.Close, "first Close reports the native failure");
        Check.Throws<IshException>(fleet.Close, "second Close reports it again: the failure did not mark the fleet closed");
        client.Dispose();
        fleet.Dispose(); // must not throw although the client is gone
    }
}
