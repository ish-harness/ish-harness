using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>HostModelProvider.Of serves a message-based model (IModelProvider or IAsyncModelProvider); a streaming request
/// gives it the ModelChunks whose chunks become the run's token events.</summary>
public static class HostModelProviderTests
{
    private sealed class Streaming : IModelProvider, IAsyncModelProvider
    {
        public readonly List<bool> Streamed = [];

        public ModelResponse Generate(IReadOnlyList<ChatMessage> messages, IReadOnlyList<IReadOnlyDictionary<string, object?>> tools,
            ModelChunks? chunks, CancellationToken cancellationToken)
        {
            Streamed.Add(chunks is not null);
            chunks?.Send("he");
            chunks?.Send("llo");
            return new ModelResponse { Content = "hello" };
        }

        public ValueTask<ModelResponse> GenerateAsync(IReadOnlyList<ChatMessage> messages, IReadOnlyList<IReadOnlyDictionary<string, object?>> tools,
            ModelChunks? chunks, CancellationToken cancellationToken) => ValueTask.FromResult(Generate(messages, tools, chunks, cancellationToken));
    }

    private static string Tokens(IEnumerable<StreamEvent> events) =>
        string.Concat(events.Where(e => e.EventType == "token").Select(e => e.Data is JsonElement { ValueKind: JsonValueKind.String } s ? s.GetString() : e.Data?.ToString()));

    [Test]
    public static async Task OfStreamsTheChunksOfABlockingAndAnAsynchronousModel()
    {
        using var client = new IshClient();
        var blocking = new Streaming();
        var events = client.Stream(new AgentRequest { UserPrompt = "hi", ModelProvider = HostModelProvider.Of((IModelProvider)blocking) }).ToList();
        Check.That(Tokens(events).Contains("llo", StringComparison.Ordinal), "blocking chunks: " + Tokens(events));
        var asynchronous = new Streaming();
        var asyncEvents = new List<StreamEvent>();
        await foreach (var item in client.StreamAsync(new AgentRequest { UserPrompt = "hi", ModelProvider = HostModelProvider.Of((IAsyncModelProvider)asynchronous) }))
            asyncEvents.Add(item);
        Check.That(Tokens(asyncEvents).Contains("llo", StringComparison.Ordinal), "async chunks: " + Tokens(asyncEvents));
        var result = client.Run(new AgentRequest { UserPrompt = "hi", ModelProvider = HostModelProvider.Of((IModelProvider)blocking) });
        Check.Equal("hello", result.GetProperty("content").GetString(), "run content");
        Check.That(blocking.Streamed.SequenceEqual([true, false]) && asynchronous.Streamed.SequenceEqual([true]), "chunks only on a streaming request");
    }
}
