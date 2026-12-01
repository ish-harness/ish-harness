using System.Text.Json;
using System.Threading.Tasks;

namespace Ish.Harness;

public sealed record EventBusEvent(string EventId, string Topic, string Source, JsonElement Payload, double Timestamp);
public sealed record EventDeliveryFailure(string EventId, string Topic, string Handler, string ErrorType, double Timestamp);

/// <summary>Pollable event bus backed by the shared Rust event runtime.</summary>
public sealed class EventBus : IDisposable
{
    private readonly IshClient _client;
    private bool _closed;
    private readonly List<CallbackRegistrationState> _callbackRegistrations = [];
    private readonly Dictionary<Func<EventBusEvent, ValueTask>, string> _callbackIds = [];
    private readonly object _callbackGate = new();
    private long _nextCallbackId;
    public string Handle { get; }
    public IReadOnlyList<EventDeliveryFailure> DeliveryFailures
    {
        get => _client.Call("events.failures", new { handle = Handle }).GetProperty("failures").EnumerateArray()
            .Select(item => new EventDeliveryFailure(item.GetProperty("event_id").GetString()!, item.GetProperty("topic").GetString()!,
                item.GetProperty("handler").GetString()!, item.GetProperty("error_type").GetString()!, item.GetProperty("timestamp").GetDouble())).ToArray();
    }

    public EventBus(IshClient client, string? topicGrammar = null, int diagnosticCapacity = 128)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var options = new Dictionary<string, object?>();
        if (topicGrammar is not null) options["grammar"] = topicGrammar;
        if (diagnosticCapacity != 128) options["diagnostic_capacity"] = diagnosticCapacity;
        Handle = _client.Call("events.create", options).GetProperty("handle").GetString()!;
    }

    public JsonElement Publish(string topic, JsonElement payload, string? source = null)
    {
        EnsureOpen();
        var result = _client.Call("events.publish", new { handle = Handle, topic, payload, source }).GetProperty("event").Clone();
        DeliverCallbacks([result]);
        return result;
    }

    public IReadOnlyList<JsonElement> PublishBatch(IReadOnlyList<JsonElement> events, string? source = null)
    {
        EnsureOpen();
        var published = _client.Call("events.publish_batch", new { handle = Handle, events, source }).GetProperty("events")
            .EnumerateArray().Select(item => item.Clone()).ToArray();
        DeliverCallbacks(published);
        return published;
    }

    public string Subscribe(string? pattern = null)
    {
        EnsureOpen();
        return _client.Call("events.subscribe", new { handle = Handle, pattern }).GetProperty("subscription").GetString()!;
    }

    public IDisposable Subscribe(string? pattern, Action<EventBusEvent> handler)
    {
        ArgumentNullException.ThrowIfNull(handler);
        return Subscribe(pattern, value => { handler(value); return ValueTask.CompletedTask; });
    }

    public IDisposable Subscribe(string? pattern, Func<EventBusEvent, ValueTask> handler)
    {
        ArgumentNullException.ThrowIfNull(handler);
        EnsureOpen();
        string callbackId;
        string registrationId;
        lock (_callbackGate)
        {
            if (_callbackIds.TryGetValue(handler, out var existingCallbackId))
            {
                callbackId = existingCallbackId;
            }
            else
            {
                callbackId = $"csharp-callback-{++_nextCallbackId}";
                _callbackIds.Add(handler, callbackId);
            }
            var result = _client.Call("events.callback.register", new
            {
                handle = Handle,
                callback_id = callbackId,
                pattern,
                handler_label = "handler",
            });
            registrationId = result.GetProperty("registration_id").GetString()
                ?? throw new IshException("Rust did not return an event callback registration ID.");
            _callbackRegistrations.Add(new CallbackRegistrationState(registrationId, callbackId, "handler", handler));
        }
        return new CallbackRegistration(() =>
        {
            lock (_callbackGate)
            {
                if (_closed) return;
                _client.Call("events.callback.unregister", new { handle = Handle, registration_id = registrationId });
                _callbackRegistrations.RemoveAll(item => item.RegistrationId == registrationId);
                if (!_callbackRegistrations.Any(item => item.CallbackId == callbackId))
                    _callbackIds.Remove(handler);
            }
        });
    }

    public void ClearDeliveryFailures()
    {
        _client.Call("events.clear_failures", new { handle = Handle });
    }

    /// <summary>Returns Rust-owned EventBus agent tool descriptors.</summary>
    public IReadOnlyList<JsonElement> GetTools(string? agentName = null)
    {
        EnsureOpen();
        return _client.Call("events.agent_tools", new { agent_name = agentName })
            .GetProperty("tools").EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    /// <summary>Executes one Rust-defined EventBus tool action.</summary>
    public string RunTool(string name, JsonElement arguments, string? agentName = null)
    {
        EnsureOpen();
        return _client.Call("events.tool_action", new { handle = Handle, name, arguments, agent_name = agentName })
            .GetProperty("text").GetString() ?? string.Empty;
    }

    public JsonElement Poll(string subscription, int? limit = null)
    {
        EnsureOpen();
        return _client.Call("events.poll", new { subscription, limit });
    }

    public IReadOnlyList<JsonElement> History()
    {
        EnsureOpen();
        return _client.Call("events.history", new { handle = Handle })
            .GetProperty("events").EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    public IReadOnlyList<JsonElement> Inbox(string agent, bool? unreadOnly = null, double? sinceTimestamp = null)
    {
        EnsureOpen();
        var options = new Dictionary<string, object?> { ["handle"] = Handle, ["agent"] = agent };
        if (unreadOnly is not null) options["unread_only"] = unreadOnly.Value;
        if (sinceTimestamp is not null) options["since_timestamp"] = sinceTimestamp.Value;
        return _client.Call("events.inbox", options)
            .GetProperty("events").EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    public bool Unsubscribe(string subscription)
    {
        EnsureOpen();
        return _client.Call("events.unsubscribe", new { subscription }).GetProperty("unsubscribed").GetBoolean();
    }

    public void ClearHistory()
    {
        EnsureOpen();
        _client.Call("events.clear_history", new { handle = Handle });
    }

    public void Dispose()
    {
        if (_closed) return;
        lock (_callbackGate)
        {
            _callbackRegistrations.Clear();
            _callbackIds.Clear();
        }
        _client.Call("handle.close", new { handle = Handle });
        _closed = true;
    }

    private void EnsureOpen()
    {
        if (_closed) throw new ObjectDisposedException(nameof(EventBus));
    }

    private void DeliverCallbacks(IReadOnlyList<JsonElement> events)
    {
        CallbackRegistrationState[] registrations;
        lock (_callbackGate) registrations = _callbackRegistrations.ToArray();
        foreach (var rawEvent in events)
        {
            var rawPayload = rawEvent.GetProperty("payload");
            var payload = rawPayload.Clone();
            if (rawPayload.ValueKind == JsonValueKind.String)
            {
                try { using var parsedPayload = JsonDocument.Parse(rawPayload.GetString()!); payload = parsedPayload.RootElement.Clone(); }
                catch (JsonException) { }
            }
            var item = new EventBusEvent(rawEvent.GetProperty("event_id").GetString()!, rawEvent.GetProperty("topic").GetString()!,
                rawEvent.GetProperty("source").GetString()!, payload, rawEvent.GetProperty("timestamp").GetDouble());
            JsonElement plan;
            try { plan = _client.Call("events.callback.plan", new { handle = Handle, topic = item.Topic }); }
            catch { continue; }
            var handlersById = registrations
                .GroupBy(registration => registration.CallbackId, StringComparer.Ordinal)
                .ToDictionary(group => group.Key, group => group.First(), StringComparer.Ordinal);
            foreach (var callback in plan.GetProperty("callbacks").EnumerateArray())
            {
                var callbackId = callback.GetProperty("callback_id").GetString() ?? string.Empty;
                if (!handlersById.TryGetValue(callbackId, out var registration)) continue;
                var handlerLabel = callback.GetProperty("handler_label").GetString() ?? registration.HandlerLabel;
                try
                {
                    var pending = registration.Handler(item);
                    if (pending.IsCompleted) pending.GetAwaiter().GetResult();
                    else _ = ObserveCallbackAsync(pending.AsTask(), item, handlerLabel);
                }
                catch { RecordDeliveryFailure(item, handlerLabel); }
            }
        }
    }

    private async Task ObserveCallbackAsync(Task pending, EventBusEvent item, string handlerLabel)
    {
        try { await pending.ConfigureAwait(false); }
        catch { RecordDeliveryFailure(item, handlerLabel); }
    }

    private void RecordDeliveryFailure(EventBusEvent item, string handlerLabel)
    {
        _client.Call("events.callback.failure", new
        {
            handle = Handle, event_id = item.EventId, topic = item.Topic, handler_label = handlerLabel,
        });
    }

    private sealed record CallbackRegistrationState(
        string RegistrationId, string CallbackId, string HandlerLabel,
        Func<EventBusEvent, ValueTask> Handler);

    private sealed class CallbackRegistration(Action dispose) : IDisposable
    {
        private Action? _dispose = dispose;
        public void Dispose() => Interlocked.Exchange(ref _dispose, null)?.Invoke();
    }
}
