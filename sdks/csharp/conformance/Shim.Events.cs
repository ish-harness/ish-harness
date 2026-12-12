// Shim.Events.cs is TEST-HARNESS GLUE, not SDK code (see Shim.cs). Adapters over the generated typed handles
// (EventsHandle, EventsMailboxHandle, MetricsHandle, OtelExporterHandle). Each member builds the generated request
// record (J.Req) and returns the response as the JSON value the runner reads.

using System.Text.Json;
using Ish.Harness;
using Gen = Ish.Harness;

namespace Ish.Conformance.Glue;

public sealed class EventBus : IDisposable
{
    private readonly EventsHandle _h;
    private readonly IshClient _client;

    public EventBus(IshClient client) => (_client, _h) = (client, client.G.EventsCreateHandle());

    public JsonElement Publish(string topic, JsonElement payload, string? source = null) =>
        J.El(_h.Publish(J.Req<EventsPublishRequest>(new { topic, payload, source }))).GetProperty("event").Clone();

    public string Subscribe(string? pattern = null) =>
        J.El(_h.Subscribe(J.Req<EventsSubscribeRequest>(new { pattern }))).GetProperty("subscription").GetString()!;

    public JsonElement Poll(string subscription, int? limit = null) =>
        J.El(_client.G.EventsPoll(J.Req<EventsPollRequest>(new { subscription, limit })));

    public IReadOnlyList<JsonElement> History() =>
        J.El(_h.History()).GetProperty("events").EnumerateArray().Select(item => item.Clone()).ToArray();

    public IReadOnlyList<JsonElement> Inbox(string agent, bool? unreadOnly = null, double? sinceTimestamp = null) =>
        J.El(_h.Inbox(J.Req<EventsInboxRequest>(new { agent, unread_only = unreadOnly, since_timestamp = sinceTimestamp }))).GetProperty("events")
            .EnumerateArray().Select(item => item.Clone()).ToArray();

    public void Dispose() => _h.Dispose();
}

public sealed class BoundedMailbox : IDisposable
{
    private readonly EventsMailboxHandle _h;
    private readonly IshClient _client;

    public BoundedMailbox(IshClient client, int? maxQueueMessages = null, long? maxQueueBytes = null,
        long? maxMessageBytes = null, long? maxTenantBacklogBytes = null) =>
        (_client, _h) = (client, client.G.EventsMailboxCreateHandle(J.Req<EventsMailboxCreateRequest>(new
        {
            max_queue_messages = maxQueueMessages, max_queue_bytes = maxQueueBytes,
            max_message_bytes = maxMessageBytes, max_tenant_backlog_bytes = maxTenantBacklogBytes,
        })));

    public long Send(string topic, JsonElement payload) =>
        J.El(_h.Send(J.Req<EventsMailboxSendRequest>(new { topic, payload }))).GetProperty("sequence").GetInt64();

    public JsonElement Stats() => J.El(_h.Stats());

    public IReadOnlyDictionary<string, string> StaticTelemetryTags(string messageClass, string status)
    {
        var tags = J.El(_client.G.EventsMailboxTelemetryTags(J.Req<EventsMailboxTelemetryTagsRequest>(new { message_class = messageClass, status }))).GetProperty("tags");
        return new Dictionary<string, string>
        {
            ["event_class"] = tags.GetProperty("event_class").GetString()!,
            ["status"] = tags.GetProperty("status").GetString()!,
        };
    }

    public void Dispose() => _h.Dispose();
}

public sealed class Metrics : IDisposable
{
    private readonly MetricsHandle _h;
    public Metrics(IshClient client) => _h = client.G.MetricsCreateHandle();
    public void RecordCall(string entityType, double? durationMs = null) =>
        _h.RecordCall(J.Req<MetricsRecordCallRequest>(new { entity_type = entityType, duration_ms = durationMs }));
    public void RecordError() => _h.RecordError();
    public void OnLifecycle(JsonElement request) => _h.OnLifecycle(J.Req<MetricsOnLifecycleRequest>(new { request }));
    public JsonElement Snapshot() => J.El(_h.Snapshot());
    public void Dispose() => _h.Dispose();
}

public sealed record OTelInterceptorOptions(string? Endpoint = null, string? ServiceName = null,
    IReadOnlyDictionary<string, string>? Headers = null, string? TraceExportData = null,
    bool? ExportToMemory = null, bool? Disabled = null, double? ExportTimeoutSeconds = null);

public class OTelInterceptor : IDisposable
{
    private readonly OtelExporterHandle _h;

    public OTelInterceptor(IshClient client, OTelInterceptorOptions? options = null, bool? genai = null,
        string? preset = null, string? apiKey = null, string? secretKey = null)
    {
        var o = options ?? new OTelInterceptorOptions();
        _h = client.G.OtelExporterCreateHandle(J.Req<OtelExporterCreateRequest>(new
        {
            preset, endpoint = o.Endpoint, headers = o.Headers, api_key = apiKey, secret_key = secretKey,
            service_name = o.ServiceName, trace_export_data = o.TraceExportData, export_to_memory = o.ExportToMemory,
            disabled = o.Disabled, export_timeout = o.ExportTimeoutSeconds, genai,
        }));
    }

    public IReadOnlyList<JsonElement> ExportedSpans =>
        J.El(_h.Spans()).GetProperty("spans").EnumerateArray().Select(span => span.Clone()).ToArray();

    public void OnLifecycle(JsonElement request) => _h.OnLifecycle(J.Req<OtelExporterOnLifecycleRequest>(new { request }));
    public void Dispose() => _h.Dispose();
}

public sealed class OTelGenAIInterceptor(IshClient client, OTelInterceptorOptions? options = null)
    : OTelInterceptor(client, options, genai: true);
