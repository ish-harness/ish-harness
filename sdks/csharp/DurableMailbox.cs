using System.Text.Json;

namespace Ish.Harness;

/// <summary>SQLite-backed mailbox with Rust-managed leases and acknowledgements.</summary>
public sealed class DurableMailbox : IDisposable
{
    private readonly IshClient _client;
    private bool _closed;
    public string Handle { get; }

    public DurableMailbox(IshClient client, string path, int? maxQueueMessages = null,
        long? maxQueueBytes = null, long? maxMessageBytes = null,
        long? maxTenantBacklogBytes = null, string? tenantId = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var options = new Dictionary<string, object?> { ["path"] = path };
        if (maxQueueMessages is not null) options["max_queue_messages"] = maxQueueMessages.Value;
        if (maxQueueBytes is not null) options["max_queue_bytes"] = maxQueueBytes.Value;
        if (maxMessageBytes is not null) options["max_message_bytes"] = maxMessageBytes.Value;
        if (maxTenantBacklogBytes is not null) options["max_tenant_backlog_bytes"] = maxTenantBacklogBytes.Value;
        if (tenantId is not null) options["tenant_id"] = tenantId;
        Handle = _client.Call("events.durable_mailbox.open", options).GetProperty("handle").GetString()!;
    }

    public long Send(string topic, JsonElement payload)
    {
        EnsureOpen();
        return _client.Call("events.durable_mailbox.send", new { handle = Handle, topic, payload })
            .GetProperty("sequence").GetInt64();
    }

    public JsonElement? Pop()
    {
        EnsureOpen();
        var message = _client.Call("events.durable_mailbox.pop", new { handle = Handle }).GetProperty("message");
        return message.ValueKind == JsonValueKind.Null ? null : message.Clone();
    }

    public JsonElement? Claim(double? leaseSeconds = null)
    {
        EnsureOpen();
        var payload = new Dictionary<string, object> { ["handle"] = Handle };
        if (leaseSeconds.HasValue) payload["lease_seconds"] = leaseSeconds.Value;
        var claim = _client.Call("events.durable_mailbox.claim", payload)
            .GetProperty("claim");
        return claim.ValueKind == JsonValueKind.Null ? null : claim.Clone();
    }

    public bool Ack(long sequence, string leaseToken)
    {
        EnsureOpen();
        return _client.Call("events.durable_mailbox.ack", new { handle = Handle, seq = sequence, lease_token = leaseToken })
            .GetProperty("acknowledged").GetBoolean();
    }

    public JsonElement Stats()
    {
        EnsureOpen();
        return _client.Call("events.durable_mailbox.stats", new { handle = Handle });
    }

    public void Dispose()
    {
        if (_closed) return;
        _client.Call("events.durable_mailbox.close", new { handle = Handle });
        _closed = true;
    }

    private void EnsureOpen()
    {
        if (_closed) throw new ObjectDisposedException(nameof(DurableMailbox));
    }
}
