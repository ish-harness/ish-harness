// ObservabilityMcpCases.cs is test-harness glue: the MetricsInterceptor, OTelInterceptor, McpClient and McpToolSet
// facade conformance cases run through the generated facades.

using System.Text.Json;
using Gen = Ish.Harness;

namespace Ish.Conformance.Glue;

internal static class ObservabilityMcpCases
{
    public static readonly string[] Kinds =
    [
        "metrics_interceptor_facade", "otel_interceptor_facade", "mcp_client_facade", "mcp_tool_set_facade",
        "model_providers_facade",
    ];

    private static JsonElement Wire(object? value) => JsonDocument.Parse(JsonSerializer.Serialize(value, Gen.IshJson.Options)).RootElement.Clone();

    private static T Req<T>(string json) => JsonSerializer.Deserialize<T>(json, Gen.IshJson.Options)!;

    private static string? Code(Action action)
    {
        try { action(); return null; }
        catch (Gen.IshException error) { return error.Code; }
    }

    private static bool Rejected(Action action)
    {
        try { action(); return false; }
        catch (Gen.IshException) { return true; }
    }

    private static List<string> LifecycleRequests(JsonElement testCase) =>
        testCase.GetProperty("lifecycle_requests").EnumerateArray().Select(item => item.GetRawText()).ToList();

    private static IReadOnlyList<string> McpCommand() =>
        JsonSerializer.Deserialize<List<string>>(Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MCP_SERVER_COMMAND")!)!;

    public static JsonElement Run(IshClient wrapper, string caseJson)
    {
        var client = wrapper.G;
        var testCase = JsonDocument.Parse(caseJson).RootElement.Clone();
        var kind = testCase.GetProperty("kind").GetString();
        return Wire(kind switch
        {
            "metrics_interceptor_facade" => Metrics(client, testCase),
            "otel_interceptor_facade" => OTel(client, testCase),
            "mcp_client_facade" => Client(client),
            "mcp_tool_set_facade" => ToolSet(client),
            "model_providers_facade" => Providers(client),
            _ => throw new InvalidOperationException($"not an observability or MCP facade case kind: {kind}"),
        });
    }

    private static object Metrics(Gen.IshClient client, JsonElement testCase)
    {
        var metrics = new Gen.MetricsInterceptor(client);
        foreach (var request in LifecycleRequests(testCase))
            metrics.OnLifecycle(Req<Gen.MetricsOnLifecycleRequest>($$"""{"handle":"","request":{{request}}}"""));
        metrics.RecordCall(new() { EntityType = "model", DurationMs = 2.5 });
        metrics.RecordError();
        var observer = Wire(metrics.Observer(Req<Gen.MetricsObserverRequest>("""{"handle":"","events":["after_model"],"entity_types":["model"]}""")));
        var unfiltered = Wire(metrics.Observer()).EnumerateObject().Select(property => property.Name).OrderBy(name => name, StringComparer.Ordinal).ToList();
        var results = new Dictionary<string, object?>
        {
            ["snapshot"] = metrics.Snapshot(), ["metrics"] = metrics.Metrics(), ["call_counts"] = metrics.CallCounts(),
            ["errors_count"] = metrics.ErrorsCount(), ["total_duration_ms"] = metrics.TotalDurationMs(),
            ["observer_kind"] = observer.GetProperty("kind"), ["observer_events"] = observer.GetProperty("events"),
            ["observer_entity_types"] = observer.GetProperty("entity_types"),
            ["observer_handle_matches"] = observer.GetProperty("handle").GetString() == metrics.Handle,
            ["unfiltered_observer_keys"] = unfiltered,
        };
        metrics.Dispose();
        results["closed_rejected"] = Rejected(() => metrics.Snapshot());
        return results;
    }

    private static object OTel(Gen.IshClient client, JsonElement testCase)
    {
        using var exporter = new Gen.OTelInterceptor(client, new()
        {
            ServiceName = "conformance-otel-facade", Headers = new Dictionary<string, string> { ["x-facade"] = "kept" },
            TraceExportData = "full", ExportToMemory = true, Genai = true,
        });
        using var preset = new Gen.OTelInterceptor(client, new() { Preset = "langtrace", ApiKey = "trace-token", ExportToMemory = true });
        foreach (var request in LifecycleRequests(testCase))
            exporter.OnLifecycle(Req<Gen.OtelExporterOnLifecycleRequest>($$"""{"handle":"","request":{{request}}}"""));
        var described = exporter.Describe();
        var observer = Wire(exporter.Observer(Req<Gen.OtelExporterObserverRequest>("""{"handle":"","entity_types":["model"]}""")));
        return new Dictionary<string, object?>
        {
            ["endpoint"] = exporter.Endpoint, ["service_name"] = exporter.ServiceName, ["trace_export_data"] = exporter.TraceExportData,
            ["export_to_memory"] = exporter.ExportToMemory, ["disabled"] = exporter.Disabled, ["genai"] = exporter.Genai,
            ["preset"] = exporter.Preset, ["headers"] = exporter.Headers(),
            ["describe_service_name"] = described.ServiceName, ["describe_genai"] = described.Genai, ["describe_headers"] = described.Headers,
            ["exported_span_count"] = exporter.ExportedSpans()?.Count ?? 0,
            ["observer_kind"] = observer.GetProperty("kind"), ["observer_entity_types"] = observer.GetProperty("entity_types"),
            ["observer_handle_matches"] = observer.GetProperty("handle").GetString() == exporter.Handle,
            ["preset_name"] = preset.Preset, ["preset_endpoint"] = preset.Endpoint, ["preset_headers"] = preset.Headers(),
        };
    }

    private static object Client(Gen.IshClient client)
    {
        var command = McpCommand();
        var url = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL") + "/mcp";
        var missing = Code(() => new Gen.McpClient(client).Dispose());
        var both = Code(() => new Gen.McpClient(client, new() { Command = command, Url = url }).Dispose());
        var mcp = new Gen.McpClient(client, new() { Command = command, Timeout = 5 });
        var prompt = Wire(mcp.GetPrompt(Req<Gen.McpTransportGetPromptRequest>("""{"handle":"","name":"greet","arguments":{"who":"ada"}}""")));
        var results = new Dictionary<string, object?>
        {
            ["transport"] = mcp.Transport,
            ["tool_names"] = mcp.ListTools().Select(item => item["name"]).ToList(),
            ["tool_result"] = mcp.CallTool(Req<Gen.McpTransportCallToolRequest>("""{"handle":"","name":"echo","arguments":{"value":3}}""")),
            ["resource_uris"] = mcp.ListResources().Select(item => item["uri"]).ToList(),
            ["resource_text"] = Wire(mcp.ReadResource(new() { Uri = "memo://greeting" })).GetProperty("contents")[0].GetProperty("text"),
            ["prompt_names"] = mcp.ListPrompts().Select(item => item["name"]).ToList(),
            ["prompt_text"] = prompt.GetProperty("messages")[0].GetProperty("content").GetProperty("text"),
            ["request_pong"] = Wire(mcp.Request(new() { Method = "ping" })).TryGetProperty("pong", out var pong) && pong.ValueKind == JsonValueKind.True,
            ["agent_tool_names"] = mcp.AgentTools().Select(item => item.Name).ToList(),
            ["missing_transport_code"] = missing, ["both_transports_code"] = both,
        };
        mcp.Notify(Req<Gen.McpTransportNotifyRequest>("""{"handle":"","method":"notifications/progress","params":{"token":"facade"}}"""));
        mcp.Dispose();
        results["closed_rejected"] = Rejected(() => mcp.ListTools());
        return results;
    }

    // ModelProviders: per-provider constructors and resolve, all resolved and validated by Rust (model.config).
    private static object Providers(Gen.IshClient client)
    {
        var providers = new Gen.ModelProviders(client);
        return new Dictionary<string, object?>
        {
            ["anthropic"] = providers.Anthropic(new() { Model = "claude-sonnet-4-5", MaxOutputTokens = 256 }),
            ["gemini"] = providers.Gemini(new() { Model = "gemini-2.5-flash", Temperature = 0.5 }),
            ["openai_chat"] = providers.OpenaiChat(new() { Model = "gpt-4.1-mini", RetryAttempts = 2 }),
            ["openai_responses"] = providers.OpenaiResponses(new() { Model = "gpt-4.1", Store = false }),
            ["openai_compatible"] = providers.OpenaiCompatible(new() { Model = "llama3", BaseUrl = "http://localhost:11434/v1" }),
            ["resolved_anthropic"] = providers.Resolve(new() { Model = "claude-3-5-haiku" }),
            ["resolved_gemini"] = providers.Resolve(new() { Model = "gemini-2.0-flash" }),
            ["missing_base_url_code"] = Code(() => providers.OpenaiCompatible(new() { Model = "llama3" })),
            ["missing_model_code"] = Code(() => providers.Resolve()),
        };
    }

    private static object ToolSet(Gen.IshClient client)
    {
        var command = McpCommand();
        IReadOnlyList<Gen.McpTransportAgentToolsResponseToolsItem> ownedTools;
        using (var owned = new Gen.McpToolSet(client, new Gen.McpTransportStartRequest { Command = command, Timeout = 5 }))
            ownedTools = owned.Tools();
        using var mcp = new Gen.McpClient(client, new() { Command = command, Timeout = 5 });
        var borrowed = new Gen.McpToolSet(client, mcp);
        var borrowedTools = borrowed.Tools();
        borrowed.Dispose();
        var pong = Wire(mcp.Request(new() { Method = "ping" }));
        return new Dictionary<string, object?>
        {
            ["owned_tool_names"] = ownedTools.Select(item => item.Name).ToList(),
            ["owned_required"] = Wire(ownedTools[0].Parameters).GetProperty("required"),
            ["borrowed_tool_names"] = borrowedTools.Select(item => item.Name).ToList(),
            ["client_open_after_borrowed_close"] = pong.TryGetProperty("pong", out var value) && value.ValueKind == JsonValueKind.True,
        };
    }
}
