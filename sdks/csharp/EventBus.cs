using System.Text.Json;
using System.Threading.Tasks;

namespace Ish.Harness;

public sealed record EventDeliveryFailure(string EventId, string Topic, string Handler, string ErrorType, double Timestamp);

/// <summary>Pollable event bus backed by the shared Rust event runtime.</summary>
public sealed class EventBus : IDisposable
{
    private readonly IshClient _client;
    private bool _closed;
    public string Handle { get; }
    public IReadOnlyList<EventDeliveryFailure> DeliveryFailures
    {
        get => _client.Call("events.failures", new { handle = Handle }).GetProperty("failures").EnumerateArray()
            .Select(item => new EventDeliveryFailure(item.GetProperty("event_id").GetString()!, item.GetProperty("topic").GetString()!,
                item.GetProperty("handler").GetString()!, item.GetProperty("error_type").GetString()!, item.GetProperty("timestamp").GetDouble())).ToArray();
    }

    public EventBus(IshClient client, string? topicGrammar = null, int? diagnosticCapacity = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var options = new Dictionary<string, object?>();
        if (topicGrammar is not null) options["grammar"] = topicGrammar;
        if (diagnosticCapacity.HasValue) options["diagnostic_capacity"] = diagnosticCapacity.Value;
        Handle = _client.Call("events.create", options).GetProperty("handle").GetString()!;
    }

    public JsonElement Publish(string topic, JsonElement payload, string? source = null)
    {
        return _client.Call("events.publish", new { handle = Handle, topic, payload, source }).GetProperty("event").Clone();
    }

    public IReadOnlyList<JsonElement> PublishBatch(IReadOnlyList<JsonElement> events, string? source = null)
    {
        return _client.Call("events.publish_batch", new { handle = Handle, events, source }).GetProperty("events")
            .EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    public string Subscribe(string? pattern = null)
    {
        return _client.Call("events.subscribe", new { handle = Handle, pattern }).GetProperty("subscription").GetString()!;
    }

    public void ClearDeliveryFailures()
    {
        _client.Call("events.clear_failures", new { handle = Handle });
    }

    /// <summary>Returns Rust-owned EventBus agent tool descriptors.</summary>
    public IReadOnlyList<JsonElement> GetTools(string? agentName = null)
    {
        return _client.Call("events.agent_tools", new { agent_name = agentName })
            .GetProperty("tools").EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    /// <summary>Executes one Rust-defined EventBus tool action.</summary>
    public string RunTool(string name, JsonElement arguments, string? agentName = null)
    {
        return _client.Call("events.tool_action", new { handle = Handle, name, arguments, agent_name = agentName })
            .GetProperty("text").GetString()!;
    }

    public JsonElement Poll(string subscription, int? limit = null)
    {
        return _client.Call("events.poll", new { subscription, limit });
    }

    public IReadOnlyList<JsonElement> History()
    {
        return _client.Call("events.history", new { handle = Handle })
            .GetProperty("events").EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    public IReadOnlyList<JsonElement> Inbox(string agent, bool? unreadOnly = null, double? sinceTimestamp = null)
    {
        var options = new Dictionary<string, object?> { ["handle"] = Handle, ["agent"] = agent };
        if (unreadOnly is not null) options["unread_only"] = unreadOnly.Value;
        if (sinceTimestamp is not null) options["since_timestamp"] = sinceTimestamp.Value;
        return _client.Call("events.inbox", options)
            .GetProperty("events").EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    public bool Unsubscribe(string subscription)
    {
        return _client.Call("events.unsubscribe", new { subscription }).GetProperty("unsubscribed").GetBoolean();
    }

    public void ClearHistory()
    {
        _client.Call("events.clear_history", new { handle = Handle });
    }

    public void Dispose()
    {
        if (_closed) return;
        _client.Call("handle.close", new { handle = Handle });
        _closed = true;
    }

}
