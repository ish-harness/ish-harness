using System.Text.Json;

namespace Ish.Harness;

public sealed record OTelInterceptorOptions(string? Endpoint = null, string? ServiceName = null,
    IReadOnlyDictionary<string, string>? Headers = null, string? TraceExportData = null,
    bool? ExportToMemory = null, bool? Disabled = null, double? ExportTimeoutSeconds = null);

/// <summary>Thin lifecycle adapter for the Rust-owned OTLP exporter.</summary>
public class OTelInterceptor : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _closed;

    public OTelInterceptor(IshClient client, OTelInterceptorOptions? options = null, bool? genai = null,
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
            export_to_memory = configuration.ExportToMemory,
            disabled = configuration.Disabled,
            export_timeout = configuration.ExportTimeoutSeconds,
            genai,
        });
        _handle = created.GetProperty("handle").GetString()!;
    }

    public string Handle => _handle;

    public IReadOnlyList<JsonElement> ExportedSpans => _client.Call("otel.exporter.spans", new { handle = _handle })
        .GetProperty("spans").EnumerateArray().Select(span => span.Clone()).ToArray();

    /// <summary>Assign to AgentRunRequest.Lifecycle. Rust suppresses exporter errors.</summary>
    public JsonElement? OnLifecycle(JsonElement request)
    {
        _client.Call("otel.exporter.on_lifecycle", new { handle = _handle, request });
        return null;
    }

    public void Dispose()
    {
        if (_closed) return;
        _client.Call("handle.close", new { handle = _handle });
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
