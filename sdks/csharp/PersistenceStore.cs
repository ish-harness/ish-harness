using System.Text.Json;

namespace Ish.Harness;

/// <summary>Host-owned flat JSON record storage invoked by the Rust WAL layer.</summary>
public interface IStorageConnector
{
    JsonElement? Get(string collection, string key);
    void Put(string collection, string key, JsonElement record);
    bool PutIf(string collection, string key, JsonElement record, ulong? expectedRevision);
    IReadOnlyList<JsonElement> Query(string collection, JsonElement filters, string? orderBy, bool descending, int? limit);
    IReadOnlyList<JsonElement> QueryWide(string collection, JsonElement filters, string? orderBy, bool descending, ulong? limit)
    {
        if (limit is null) return Query(collection, filters, orderBy, descending, null);
        if (limit.Value > int.MaxValue)
            throw new InvalidOperationException("StorageConnector must implement QueryWide for limits above Int32.MaxValue.");
        return Query(collection, filters, orderBy, descending, checked((int)limit.Value));
    }
    bool Delete(string collection, string key);
}

/// <summary>Typed access to Rust-owned trace, span, session, and workflow persistence.</summary>
public sealed class PersistenceStore : IDisposable
{
    public sealed record Snapshot(JsonElement Payload, long Revision);
    public sealed record SnapshotSaveResult(bool Saved, long? Revision);
    public sealed record RingBufferStats(ulong Head, ulong DurableSequence, ulong Buffered, ulong Capacity);
    public enum SideEffectStatus { PendingIntent, CommittedIntent, Executed, Completed, Failed, ManualReconciliationRequired }
    public enum SideEffectCapabilityTier { StableIdempotency, StatusLookup, Neither }
    public sealed record SideEffectIntent(string IntentId, string StepId, string IdempotencyKey,
        string ToolName, string ArgumentsJson, SideEffectCapabilityTier CapabilityTier,
        SideEffectStatus Status, double CreatedAt, double UpdatedAt, string? ResultJson = null,
        string? ErrorMessage = null);
    public sealed record IrreversibleIntentClaim(bool Claimed, string? CompletedResultJson);
    private readonly IshClient _client;
    private bool _closed;
    public string Handle { get; }

    public PersistenceStore(IshClient client, string? path = null, string? mode = null,
        ulong? capacity = null, string? overflowPolicy = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var options = new Dictionary<string, object?>();
        if (path is not null) options["path"] = path;
        if (mode is not null) options["mode"] = mode;
        if (capacity is not null) options["capacity"] = capacity;
        if (overflowPolicy is not null) options["overflow_policy"] = overflowPolicy;
        Handle = _client.Call("persistence.create", options).GetProperty("handle").GetString()!;
    }

    private PersistenceStore(IshClient client, string handle, bool _) { _client = client; Handle = handle; }

    public static PersistenceStore FromConnector(IshClient client, IStorageConnector connector,
        string mode = "DiskSync", ulong capacity = 1024, string overflowPolicy = "Reject")
    {
        ArgumentNullException.ThrowIfNull(client);
        ArgumentNullException.ThrowIfNull(connector);
        var options = JsonSerializer.Serialize(new { mode, capacity, overflow_policy = overflowPolicy });
        return new PersistenceStore(client, client.OpenStorageConnector(connector, options), true);
    }

    public static PersistenceStore FromWorkflowAdapter(IshClient client, IWorkflowPersistenceAdapter adapter)
    {
        ArgumentNullException.ThrowIfNull(client);
        ArgumentNullException.ThrowIfNull(adapter);
        return new PersistenceStore(client, client.OpenWorkflowPersistenceAdapter(adapter), true);
    }

    public void AwaitDurableAck(ulong sequence, double? timeoutMs = null)
    {
        EnsureOpen(); _client.Call("persistence.await_durable_ack", new
        { handle = Handle, seq = sequence, timeout_ms = timeoutMs });
    }
    public RingBufferStats GetRingBufferStats()
    {
        EnsureOpen(); var result = _client.Call("persistence.ring_buffer_stats", new { handle = Handle });
        return new RingBufferStats(result.GetProperty("head").GetUInt64(), result.GetProperty("durable_seq").GetUInt64(),
            result.GetProperty("buffered").GetUInt64(), result.GetProperty("capacity").GetUInt64());
    }

    public void StartTrace(string traceId, string agentName = "agent", string inputPrompt = "", double? startTime = null)
    {
        EnsureOpen(); _client.Call("persistence.trace.start", new
        { handle = Handle, trace_id = traceId, agent_name = agentName, input_prompt = inputPrompt, start_time = startTime });
    }
    public void FinishTrace(string traceId, string status = "completed", double? endTime = null)
    {
        EnsureOpen(); _client.Call("persistence.trace.finish", new
        { handle = Handle, trace_id = traceId, status, end_time = endTime });
    }
    public JsonElement ListTraces(ulong limit = 100)
    { EnsureOpen(); return _client.Call("persistence.trace.list", new { handle = Handle, limit }).GetProperty("traces").Clone(); }
    public void LogSpan(string spanId, string traceId, string name, string entityType,
        JsonElement? output = null, string? parentSpanId = null, double? durationMs = null)
    {
        EnsureOpen(); var request = new Dictionary<string, object?>
        {
            ["handle"] = Handle,
            ["span_id"] = spanId,
            ["trace_id"] = traceId,
            ["name"] = name,
            ["entity_type"] = entityType
        };
        if (output is { } value) request["output"] = value;
        if (parentSpanId is not null) request["parent_span_id"] = parentSpanId;
        if (durationMs is not null) request["duration_ms"] = durationMs;
        _client.Call("persistence.span.log", request);
    }
    public JsonElement ListSpans(string traceId)
    { EnsureOpen(); return _client.Call("persistence.span.list", new { handle = Handle, trace_id = traceId }).GetProperty("spans").Clone(); }
    public void SaveSessionMessage(string sessionId, string role, string? content = null,
        JsonElement? toolCalls = null, string? toolCallId = null, string? name = null, double? createdAt = null)
    {
        EnsureOpen(); _client.Call("persistence.session.save_message", new
        {
            handle = Handle,
            session_id = sessionId,
            role,
            content,
            tool_calls = toolCalls,
            tool_call_id = toolCallId,
            name,
            created_at = createdAt
        });
    }
    public JsonElement GetSessionMessages(string sessionId)
    { EnsureOpen(); return _client.Call("persistence.session.get_messages", new { handle = Handle, session_id = sessionId }).GetProperty("messages").Clone(); }
    public string SaveStep(string workflowId, string stepName, string? snapshotId = null, string? stepKey = null,
        string status = "completed", JsonElement? input = null, JsonElement? output = null,
        string? error = null, double durationMs = 0)
    {
        EnsureOpen(); return _client.Call("persistence.step.save", new
        {
            handle = Handle,
            snapshot_id = snapshotId,
            workflow_id = workflowId,
            step_name = stepName,
            step_key = stepKey,
            status,
            input,
            output,
            error,
            duration_ms = durationMs
        })
            .GetProperty("snapshot_id").GetString()!;
    }
    public JsonElement? GetStep(string snapshotId)
    {
        EnsureOpen(); var result = _client.Call("persistence.step.get", new { handle = Handle, snapshot_id = snapshotId }).GetProperty("step");
        return result.ValueKind == JsonValueKind.Null ? null : result.Clone();
    }
    public JsonElement GetWorkflowSteps(string workflowId)
    { EnsureOpen(); return _client.Call("persistence.workflow.steps", new { handle = Handle, workflow_id = workflowId }).GetProperty("steps").Clone(); }
    public JsonElement ListWorkflows(ulong limit = 100)
    { EnsureOpen(); return _client.Call("persistence.workflow.list", new { handle = Handle, limit }).GetProperty("workflows").Clone(); }
    public ulong SaveIntent(SideEffectIntent intent)
    {
        EnsureOpen(); ArgumentNullException.ThrowIfNull(intent);
        var value = new Dictionary<string, object?>
        {
            ["intent_id"] = intent.IntentId,
            ["step_id"] = intent.StepId,
            ["idempotency_key"] = intent.IdempotencyKey,
            ["tool_name"] = intent.ToolName,
            ["arguments_json"] = intent.ArgumentsJson,
            ["capability_tier"] = intent.CapabilityTier.ToString(),
            ["status"] = intent.Status.ToString(),
            ["created_at"] = intent.CreatedAt,
            ["updated_at"] = intent.UpdatedAt,
            ["result_json"] = intent.ResultJson,
            ["error_message"] = intent.ErrorMessage
        };
        return _client.Call("persistence.intent.save", new { handle = Handle, intent = value })
            .GetProperty("sequence").GetUInt64();
    }
    public IrreversibleIntentClaim ClaimIrreversibleIntent(SideEffectIntent intent)
    {
        EnsureOpen(); ArgumentNullException.ThrowIfNull(intent);
        var value = new Dictionary<string, object?>
        {
            ["intent_id"] = intent.IntentId,
            ["step_id"] = intent.StepId,
            ["idempotency_key"] = intent.IdempotencyKey,
            ["tool_name"] = intent.ToolName,
            ["arguments_json"] = intent.ArgumentsJson,
            ["capability_tier"] = intent.CapabilityTier.ToString(),
            ["status"] = intent.Status.ToString(),
            ["created_at"] = intent.CreatedAt,
            ["updated_at"] = intent.UpdatedAt,
            ["result_json"] = intent.ResultJson,
            ["error_message"] = intent.ErrorMessage,
        };
        var result = _client.Call("persistence.intent.claim_irreversible", new { handle = Handle, intent = value });
        var completed = result.GetProperty("completed_result_json");
        return new IrreversibleIntentClaim(result.GetProperty("claimed").GetBoolean(),
            completed.ValueKind == System.Text.Json.JsonValueKind.Null ? null : completed.GetString());
    }
    public JsonElement? GetIntent(string intentId)
    {
        EnsureOpen(); var value = _client.Call("persistence.intent.get", new { handle = Handle, intent_id = intentId }).GetProperty("intent");
        return value.ValueKind == JsonValueKind.Null ? null : value.Clone();
    }
    public JsonElement? GetIntentByIdempotencyKey(string key)
    {
        EnsureOpen(); var value = _client.Call("persistence.intent.get_by_key", new { handle = Handle, idempotency_key = key }).GetProperty("intent");
        return value.ValueKind == JsonValueKind.Null ? null : value.Clone();
    }
    public ulong UpdateIntentStatus(string intentId, SideEffectStatus status, string? resultJson = null, string? error = null)
    {
        EnsureOpen(); return _client.Call("persistence.intent.update", new
        { handle = Handle, intent_id = intentId, status = status.ToString(), result_json = resultJson, error })
            .GetProperty("sequence").GetUInt64();
    }
    public void SaveSnapshot(string snapshotId, JsonElement payload, double? updatedAt = null)
    {
        EnsureOpen(); var request = new Dictionary<string, object?>
        { ["handle"] = Handle, ["snapshot_id"] = snapshotId, ["payload"] = payload };
        if (updatedAt is not null) request["updated_at"] = updatedAt;
        _client.Call("persistence.snapshot.save", request);
    }
    public Snapshot? GetSnapshot(string snapshotId)
    {
        EnsureOpen(); var result = _client.Call("persistence.snapshot.get", new { handle = Handle, snapshot_id = snapshotId });
        var payload = result.GetProperty("payload"); var revision = result.GetProperty("revision");
        return payload.ValueKind == JsonValueKind.Null || revision.ValueKind == JsonValueKind.Null
            ? null : new Snapshot(payload.Clone(), revision.GetInt64());
    }
    public SnapshotSaveResult SaveSnapshotClaimed(string snapshotId, long expectedRevision, string claimToken,
        JsonElement payload, double? updatedAt = null)
    {
        EnsureOpen(); var request = new Dictionary<string, object?>
        {
            ["handle"] = Handle,
            ["snapshot_id"] = snapshotId,
            ["expected_revision"] = expectedRevision,
            ["claim_token"] = claimToken,
            ["payload"] = payload
        };
        if (updatedAt is not null) request["updated_at"] = updatedAt;
        var result = _client.Call("persistence.snapshot.save_claimed", request);
        var revision = result.GetProperty("revision");
        return new SnapshotSaveResult(result.GetProperty("saved").GetBoolean(),
            revision.ValueKind == JsonValueKind.Null ? null : revision.GetInt64());
    }
    public bool ClaimResume(string snapshotId, long expectedRevision, string claimToken)
    { EnsureOpen(); return _client.Call("persistence.snapshot.claim_resume", new { handle = Handle, snapshot_id = snapshotId, expected_revision = expectedRevision, claim_token = claimToken }).GetProperty("claimed").GetBoolean(); }
    public bool FinishResume(string snapshotId, string claimToken, string status)
    { EnsureOpen(); return _client.Call("persistence.snapshot.finish_resume", new { handle = Handle, snapshot_id = snapshotId, claim_token = claimToken, status }).GetProperty("finished").GetBoolean(); }
    public JsonElement? GetResumeClaim(string snapshotId)
    {
        EnsureOpen(); var claim = _client.Call("persistence.snapshot.get_resume_claim", new { handle = Handle, snapshot_id = snapshotId }).GetProperty("claim");
        return claim.ValueKind == JsonValueKind.Null ? null : claim.Clone();
    }
    public bool ReconcileResume(string snapshotId, string resolution, bool processStopped, bool safeToRetry = false)
    { EnsureOpen(); return _client.Call("persistence.snapshot.reconcile_resume", new { handle = Handle, snapshot_id = snapshotId, resolution, process_stopped = processStopped, safe_to_retry = safeToRetry }).GetProperty("reconciled").GetBoolean(); }
    public void SetDiagnosticCapacity(int capacity)
    { EnsureOpen(); _client.Call("persistence.telemetry", new { handle = Handle, action = "configure", diagnostic_capacity = capacity }); }
    public JsonElement Diagnostics()
    { EnsureOpen(); return _client.Call("persistence.telemetry", new { handle = Handle, action = "diagnostics" }).GetProperty("diagnostics").Clone(); }
    public void ClearDiagnostics()
    { EnsureOpen(); _client.Call("persistence.telemetry", new { handle = Handle, action = "clear_diagnostics" }); }
    public void RecordDiagnostic(string operation, string errorType, string message, double? timestamp = null)
    { EnsureOpen(); _client.Call("persistence.telemetry", new { handle = Handle, action = "record_diagnostic", operation, error_type = errorType, message, timestamp }); }
    public void RecordCommitLatency(double elapsedMs)
    { EnsureOpen(); _client.Call("persistence.telemetry", new { handle = Handle, action = "record_latency", elapsed_ms = elapsedMs }); }
    public JsonElement GetCommitLatencyPercentiles()
    { EnsureOpen(); return _client.Call("persistence.telemetry", new { handle = Handle, action = "latency_percentiles" }); }
    public void Flush() { EnsureOpen(); _client.Call("persistence.flush", new { handle = Handle }); }
    public void Dispose() { if (_closed) return; _client.Call("handle.close", new { handle = Handle }); _closed = true; }
    private void EnsureOpen() => ObjectDisposedException.ThrowIf(_closed, this);
}
