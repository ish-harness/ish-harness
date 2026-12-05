using System.Text.Json;

namespace Ish.Harness;

/// <summary>Portable helper operations implemented by the shared Rust runtime.</summary>
public static class NativeUtilities
{
    public sealed record EnvironmentFingerprint(IReadOnlyDictionary<string, string> FileHashes, double Timestamp);
    public sealed record OtlpSpanOptions(string TraceId, string SpanId, string? ParentSpanId = null,
        string? ServiceName = null, string? Mode = null, string? EntityType = null,
        string? EntityName = null, double? DurationMs = null, string? Error = null,
        JsonElement? Attributes = null, long? NowNs = null);

    public static EnvironmentFingerprint CaptureEnvironmentFingerprint(IshClient client, string? baseDir = null, long? maxFiles = null)
    {
        var request = new Dictionary<string, object?>();
        if (baseDir is not null) request["base_dir"] = baseDir;
        if (maxFiles is not null) request["max_files"] = maxFiles;
        var result = client.Call("env.fingerprint", request);
        var hashes = result.GetProperty("file_hashes").EnumerateObject()
            .ToDictionary(entry => entry.Name, entry => entry.Value.GetString()!, StringComparer.Ordinal);
        return new EnvironmentFingerprint(hashes, result.GetProperty("timestamp").GetDouble());
    }

    public static IReadOnlyDictionary<string, (string Expected, string Current)> VerifyEnvironmentIntegrity(
        IshClient client, IReadOnlyDictionary<string, string> fileHashes, string? baseDir = null)
    {
        var request = new Dictionary<string, object?> { ["file_hashes"] = fileHashes };
        if (baseDir is not null) request["base_dir"] = baseDir;
        var result = client.Call("env.verify", request);
        return result.GetProperty("drift").EnumerateObject().ToDictionary(
            entry => entry.Name,
            entry => (entry.Value[0].GetString()!, entry.Value[1].GetString()!),
            StringComparer.Ordinal);
    }

    public static bool AcceptsSecretPath(IshClient client, IReadOnlyList<string> secretInputPaths,
        JsonElement? schema, string path) => client.Call("tool.accepts_secret_path", new
        {
            secret_input_paths = secretInputPaths,
            schema,
            path,
        }).GetProperty("accepted").GetBoolean();

    public static JsonElement ParseTraceContext(IshClient client, string traceparent, string? tracestate = null) =>
        client.Call("trace.context.parse", new { traceparent, tracestate });

    public static string FormatTraceparent(IshClient client, string traceId, string parentId, string? traceFlags = null)
    {
        var request = new Dictionary<string, object?> { ["trace_id"] = traceId, ["parent_id"] = parentId };
        if (traceFlags is not null) request["trace_flags"] = traceFlags;
        return client.Call("trace.context.format", request).GetProperty("traceparent").GetString()!;
    }

    public static JsonElement DeriveChildTraceContext(IshClient client, string traceparent, string childSpanId, string? tracestate = null) =>
        client.Call("trace.context.child", new { traceparent, child_span_id = childSpanId, tracestate });

    public static JsonElement ProjectOtelValue(IshClient client, JsonElement value, string? mode = null)
    {
        var request = new Dictionary<string, object?> { ["value"] = value };
        if (mode is not null) request["mode"] = mode;
        return client.Call("otel.project", request).GetProperty("projected").Clone();
    }

    public static JsonElement BuildOtlpSpan(IshClient client, OtlpSpanOptions options)
    {
        var request = new Dictionary<string, object?>();
        if (options.ServiceName is not null) request["service_name"] = options.ServiceName;
        if (options.Mode is not null) request["mode"] = options.Mode;
        request["trace_id"] = options.TraceId;
        request["span_id"] = options.SpanId;
        if (options.ParentSpanId is not null) request["parent_span_id"] = options.ParentSpanId;
        if (options.EntityType is not null) request["entity_type"] = options.EntityType;
        if (options.EntityName is not null) request["entity_name"] = options.EntityName;
        if (options.DurationMs.HasValue) request["duration_ms"] = options.DurationMs.Value;
        if (options.Error is not null) request["error"] = options.Error;
        if (options.Attributes.HasValue) request["attributes"] = options.Attributes.Value;
        if (options.NowNs.HasValue) request["now_ns"] = options.NowNs.Value;
        return client.Call("otel.build_span", request);
    }

    public static string GenerateId(IshClient client, string? prefix = null, int? hexChars = null)
    {
        var request = new Dictionary<string, object?>();
        if (prefix is not null) request["prefix"] = prefix;
        if (hexChars.HasValue) request["hex_chars"] = hexChars.Value;
        return client.Call("id.generate", request).GetProperty("id").GetString()!;
    }

    public static bool ModelSupportsTemperature(IshClient client, string model) =>
        client.Call("model.supports_temperature", new { model }).GetProperty("supported").GetBoolean();
}

public sealed class Plan : IDisposable
{
    public sealed record PlanStep(string Id, string Title, string Status, string? Notes);
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;
    public Plan(IshClient client)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _handle = client.Call("plan.create").GetProperty("handle").GetString()!;
    }
    public string Update(IEnumerable<JsonElement> steps)
    {
        return _client.Call("plan.update", new { handle = _handle, steps = steps.Select(step => step.Clone()).ToArray() }).GetProperty("markdown").GetString()!;
    }
    public IReadOnlyList<PlanStep> Steps()
    {
        return _client.Call("plan.steps", new { handle = _handle }).GetProperty("steps").EnumerateArray()
            .Select(step => new PlanStep(
                step.GetProperty("id").GetString()!,
                step.GetProperty("title").GetString()!,
                step.GetProperty("status").GetString()!,
                step.GetProperty("notes").ValueKind == JsonValueKind.Null ? null : step.GetProperty("notes").GetString()))
            .ToArray();
    }
    public string ToMarkdown() { return _client.Call("plan.markdown", new { handle = _handle }).GetProperty("markdown").GetString()!; }
    /// <summary>Returns the Rust-defined update-plan tool for an AgentRunRequest.</summary>
    public IReadOnlyList<AgentTool> AgentTools()
    {
        var descriptors = _client.Call("plan.markdown", new { handle = _handle }).GetProperty("tools");
        return JsonSerializer.Deserialize<AgentTool[]>(descriptors.GetRawText(), IshClient.JsonDefaults.Options)
            ?? throw new IshException("Rust returned an invalid plan tool catalog.");
    }
    public void Dispose() { if (_disposed) return; _client.Call("handle.close", new { handle = _handle }); _disposed = true; }
}

public sealed class CycleDetector : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;
    // Rust treats negative values as absent. Use one as the optional-argument sentinel.
    public CycleDetector(IshClient client, int maxRepeatedCalls = -1, int windowSize = -1)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _handle = client.Call("cycle_detector.create", new
        {
            max_repeated_calls = maxRepeatedCalls == -1 ? (int?)null : maxRepeatedCalls,
            window_size = windowSize == -1 ? (int?)null : windowSize,
        }).GetProperty("handle").GetString()!;
    }
    public JsonElement Record(string toolName, string payloadHash)
    {
        return _client.Call("cycle_detector.record", new { handle = _handle, tool_name = toolName, payload_hash = payloadHash });
    }
    public JsonElement RecordEvent(string toolName, object? payload)
    {
        return _client.Call("cycle_detector.record_event", new { handle = _handle, tool_name = toolName, payload_json = JsonSerializer.Serialize(payload, IshClient.JsonDefaults.Options) });
    }
    public JsonElement BeforeTool(string toolName, object? payload, string? action = null)
    {
        return _client.Call("cycle_detector.before_tool", new { handle = _handle, tool_name = toolName, payload, action });
    }
    public IReadOnlyList<JsonElement> History()
    {
        return _client.Call("cycle_detector.history", new { handle = _handle }).GetProperty("cycles").EnumerateArray().Select(item => item.Clone()).ToArray();
    }
    public void Dispose() { if (_disposed) return; _client.Call("handle.close", new { handle = _handle }); _disposed = true; }
}

/// <summary>Rust metrics accumulator shared with Python's MetricsInterceptor.</summary>
public sealed class Metrics : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;
    public string Handle => _handle;

    public Metrics(IshClient client)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _handle = client.Call("metrics.create").GetProperty("handle").GetString()!;
    }
    public void RecordCall(string entityType, double? durationMs = null)
    {
        _client.Call("metrics.record_call", new { handle = _handle, entity_type = entityType, duration_ms = durationMs });
    }
    public void RecordError() { _client.Call("metrics.record_error", new { handle = _handle }); }
    public void OnLifecycle(JsonElement request) { _client.Call("metrics.on_lifecycle", new { handle = _handle, request }); }
    public JsonElement Snapshot() { return _client.Call("metrics.snapshot", new { handle = _handle }); }
    public void Dispose() { if (_disposed) return; _client.Call("handle.close", new { handle = _handle }); _disposed = true; }
}

/// <summary>Lifecycle adapter backed by the shared Rust metrics accumulator.</summary>
public sealed class MetricsInterceptor : IDisposable
{
    private readonly Metrics _metrics;

    public string Handle => _metrics.Handle;

    public MetricsInterceptor(IshClient client) => _metrics = new Metrics(client);

    public void OnLifecycle(JsonElement request)
    {
        _metrics.OnLifecycle(request);
    }

    public JsonElement Snapshot() => _metrics.Snapshot();

    public void Dispose() => _metrics.Dispose();
}

public sealed class GuardrailChecker : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;
    public GuardrailChecker(IshClient client, IEnumerable<string>? deniedCommands = null, IEnumerable<string>? blockedKeywords = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var request = new Dictionary<string, object?>();
        if (deniedCommands is not null) request["denied_commands"] = deniedCommands;
        if (blockedKeywords is not null) request["blocked_keywords"] = blockedKeywords;
        _handle = client.Call("guardrail.create", request).GetProperty("handle").GetString()!;
    }
    public JsonElement? Check(string payload)
    {
        var result = _client.Call("guardrail.check", new { handle = _handle, payload }).GetProperty("violation");
        return result.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined ? null : result.Clone();
    }
    public void Dispose() { if (_disposed) return; _client.Call("handle.close", new { handle = _handle }); _disposed = true; }
}
