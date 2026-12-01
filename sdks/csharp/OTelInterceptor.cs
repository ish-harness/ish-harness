using System.Text.Json;

namespace Ish.Harness;

public sealed record OTelInterceptorOptions(string? Endpoint = null, string? ServiceName = null,
    IReadOnlyDictionary<string, string>? Headers = null, string? TraceExportData = null,
    bool ExportToMemory = false, bool Disabled = false, double ExportTimeoutSeconds = 0.0);

/// <summary>Thin lifecycle adapter for the Rust-owned OTLP exporter.</summary>
public class OTelInterceptor : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _closed;

    public OTelInterceptor(IshClient client, OTelInterceptorOptions? options = null, bool genai = false,
        string? preset = null, string? apiKey = null, string? secretKey = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var configuration = options ?? new OTelInterceptorOptions();
        var created = _client.Call("otel.exporter.create", new
        {
            preset,
            endpoint = configuration.Endpoint,
            headers = configuration.Headers,
            api_key = apiKey,
            secret_key = secretKey,
            service_name = configuration.ServiceName,
            trace_export_data = configuration.TraceExportData,
            export_to_memory = configuration.ExportToMemory ? true : (bool?)null,
            disabled = configuration.Disabled ? true : (bool?)null,
            export_timeout = configuration.ExportTimeoutSeconds > 0
                ? configuration.ExportTimeoutSeconds
                : (double?)null,
            genai = genai ? true : (bool?)null,
        });
        _handle = created.GetProperty("handle").GetString()!;
    }

    public IReadOnlyList<JsonElement> ExportedSpans => _client.Call("otel.exporter.spans", new { handle = _handle })
        .GetProperty("spans").EnumerateArray().Select(span => span.Clone()).ToArray();

    /// <summary>Assign to AgentRunRequest.Lifecycle. Rust suppresses exporter errors.</summary>
    public JsonElement? OnLifecycle(JsonElement request)
    {
        if (_closed) return null;
        try { _client.Call("otel.exporter.on_lifecycle", new { handle = _handle, request }); }
        catch { /* Export failures must not affect the agent run. */ }
        return null;
    }

    public void Dispose()
    {
        if (_closed) return;
        try { _client.Call("handle.close", new { handle = _handle }); }
        catch { }
        _closed = true;
    }
}

/// <summary>OpenLLMetry GenAI semantic conventions over the Rust OTLP exporter.</summary>
public sealed class OTelGenAIInterceptor : OTelInterceptor
{
    public OTelGenAIInterceptor(IshClient client, OTelInterceptorOptions? options = null,
        string? preset = null, string? apiKey = null, string? secretKey = null)
        : base(client, options, genai: true, preset: preset, apiKey: apiKey, secretKey: secretKey) { }
}
