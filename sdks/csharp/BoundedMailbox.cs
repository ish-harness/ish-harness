using System.Text.Json;

namespace Ish.Harness;

/// <summary>Bounded in-memory mailbox with Rust quota and overflow enforcement.</summary>
public sealed class BoundedMailbox : IDisposable
{
    private readonly IshClient _client;
    private bool _closed;
    public string Handle { get; }

    public BoundedMailbox(IshClient client, int? maxQueueMessages = null, long? maxQueueBytes = null,
        long? maxMessageBytes = null, long? maxTenantBacklogBytes = null,
        string? overflowPolicy = null, string? tenantId = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        Handle = _client.Call("events.mailbox.create", new
        {
            max_queue_messages = maxQueueMessages,
            max_queue_bytes = maxQueueBytes,
            max_message_bytes = maxMessageBytes,
            max_tenant_backlog_bytes = maxTenantBacklogBytes,
            overflow_policy = overflowPolicy,
            tenant_id = tenantId
        }).GetProperty("handle").GetString()!;
    }
    public long Send(string topic, JsonElement payload, string? messageClass = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = Handle, ["topic"] = topic, ["payload"] = payload };
        if (messageClass is not null) request["message_class"] = messageClass;
        return _client.Call("events.mailbox.send", request)
            .GetProperty("sequence").GetInt64();
    }
    public JsonElement? Pop()
    {
        var message = _client.Call("events.mailbox.pop", new { handle = Handle }).GetProperty("message");
        return message.ValueKind == JsonValueKind.Null ? null : message.Clone();
    }
    public JsonElement Stats()
    {
        return _client.Call("events.mailbox.stats", new { handle = Handle });
    }
    public IReadOnlyList<JsonElement> DrainDeliveryGaps()
    {
        return _client.Call("events.mailbox.delivery_gaps", new { handle = Handle }).GetProperty("delivery_gaps")
            .EnumerateArray().Select(item => item.Clone()).ToArray();
    }
    public IReadOnlyDictionary<string, string> StaticTelemetryTags(string messageClass, string status)
    {
        var tags = _client.Call("events.mailbox.telemetry_tags", new { message_class = messageClass, status })
            .GetProperty("tags");
        return new Dictionary<string, string>
        {
            ["event_class"] = tags.GetProperty("event_class").GetString()!,
            ["status"] = tags.GetProperty("status").GetString()!,
        };
    }
    public void Dispose()
    {
        if (_closed) return;
        _client.Call("handle.close", new { handle = Handle });
        _closed = true;
    }

}
