using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>
/// How a stream ends when its run fails or is cancelled, the same in every SDK: the loop ends with no error after the events, and <c>Result()</c>
/// reports the run's own outcome (its failure with its code and message, or the response with stop reason cancelled). A session turn that fails ends
/// its prompt stream and the session's event stream with turn_end (stop reason error, the failure's message).
/// </summary>
public static class StreamOutcomeTests
{
    private static Agent FailingAgent() => new(modelHandler: (_, _) => throw new InvalidOperationException("the model is down"));

    /// <summary>The result of a stream whose run failed: the run's own failure, with its code and message.</summary>
    private static void CheckRunFailure(AgentStream stream, string message)
    {
        var error = Check.Throws<IshException>(() => stream.Result(), "the result of a failed run");
        Check.Equal("model_failure", error.Code, "code");
        Check.That(error.Message.Contains(message, StringComparison.Ordinal), $"the failure's message: {error.Message}");
    }

    [Test]
    public static void AFailedStreamedRunEndsTheLoopAndItsResultReportsTheFailure()
    {
        using var stream = FailingAgent().Stream("x");
        var events = new List<StreamEvent>();
        foreach (var item in stream) events.Add(item);
        Check.Equal(0, events.Count, "events of a failed run");
        CheckRunFailure(stream, "the model is down");
    }

    [Test]
    public static async Task AFailedStreamedRunEndsTheAsyncLoopAndItsResultReportsTheFailure()
    {
        await using var stream = await FailingAgent().StreamAsync("x");
        var events = new List<StreamEvent>();
        await foreach (var item in stream) events.Add(item);
        Check.Equal(0, events.Count, "events of a failed run");
        CheckRunFailure(stream, "the model is down");
    }

    [Test]
    public static void ACancelledStreamedRunEndsTheLoopAndItsResultIsCancelled()
    {
        var cancellation = new Cancellation();
        var agent = new Agent(modelHandler: (_, _) =>
        {
            cancellation.Cancel();
            return new ModelResponse { Content = "done" };
        });
        using var stream = agent.Stream("x", cancellation: cancellation);
        foreach (var _ in stream)
        {
        }
        Check.Equal(StopReason.Cancelled, stream.Result().StopReason, "the stop reason of a cancelled run");
    }

    /// <summary>A loopback model server that refuses every request (HTTP 400): a session turn fails.</summary>
    private static readonly Lazy<Dictionary<string, object?>> FailingModelConfig = new(() =>
    {
        var listener = new TcpListener(IPAddress.Loopback, 0);
        listener.Start();
        var body = Encoding.UTF8.GetBytes("{\"error\":{\"message\":\"the provider is down\",\"type\":\"invalid_request_error\"}}");
        var head = Encoding.ASCII.GetBytes($"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {body.Length}\r\nConnection: close\r\n\r\n");
        _ = Task.Run(async () =>
        {
            while (true)
            {
                var client = await listener.AcceptTcpClientAsync();
                _ = Task.Run(() => Refuse(client, head, body));
            }
        });
        return new Dictionary<string, object?>
        {
            ["provider"] = "openai_chat",
            ["name"] = "fixture",
            ["base_url"] = $"http://127.0.0.1:{((IPEndPoint)listener.LocalEndpoint).Port}/v1",
            ["api_key"] = "fixture",
            ["retry_attempts"] = 0,
        };
    });

    private static void Refuse(TcpClient client, byte[] head, byte[] body)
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
                var headers = Encoding.ASCII.GetString(received.ToArray()).ToLowerInvariant();
                var at = headers.IndexOf("content-length:", StringComparison.Ordinal);
                var length = at < 0 ? 0 : int.Parse(headers[(at + 15)..].Split('\r')[0].Trim());
                var buffer = new byte[length];
                var read = 0;
                while (read < length)
                {
                    var got = stream.Read(buffer, read, length - read);
                    if (got == 0) break;
                    read += got;
                }
                stream.Write(head);
                stream.Write(body);
            }
            catch (IOException)
            {
            }
        }
    }

    [Test]
    public static void AFailedSessionTurnEndsItsStreamsWithTurnEndAndItsResultReportsTheFailure()
    {
        using var session = new Agent(modelConfig: FailingModelConfig.Value).StartSession();
        using (var turn = session.Prompt("x"))
        {
            StreamEvent? last = null;
            foreach (var item in turn) last = item;
            Check.That(last is not null, "the events of a failed turn");
            Check.Equal("turn_end", last!.EventType, "the last event of a failed turn");
            var data = JsonSerializer.SerializeToNode(last.Data)!.AsObject();
            Check.Equal("error", data["stop_reason"]?.GetValue<string>(), "the turn's stop reason");
            Check.That((data["message"]?.GetValue<string>() ?? "").Contains("the provider is down", StringComparison.Ordinal), $"the turn's message: {data}");
            CheckRunFailure(turn, "the provider is down");
        }
        using var log = session.Events();
        JsonObject? ended = null;
        foreach (var item in log)
        {
            if (item.Kind == CoreEventKind.TurnEnd)
            {
                ended = item.Payload;
                break;
            }
        }
        Check.That(ended is not null, "turn_end in the session's event stream");
        Check.Equal("error", ended!["stop_reason"]?.GetValue<string>(), "the turn's stop reason in the log");
        Check.That((ended["message"]?.GetValue<string>() ?? "").Contains("the provider is down", StringComparison.Ordinal), $"the turn's message in the log: {ended}");
    }
}
