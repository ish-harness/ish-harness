using System.Text.Json;

namespace Ish.Harness;

/// <summary>Transport-independent MCP JSON-RPC helpers implemented by Rust.</summary>
public sealed class McpProtocol
{
    private readonly IshClient _client;
    public McpProtocol(IshClient client) => _client = client;

    public JsonElement ClientRequest(JsonElement id, string method, JsonElement parameters,
        string? protocolVersion = null, string? clientName = null, string? clientVersion = null) =>
        _client.Call("mcp.client.request", new
        {
            id,
            method,
            @params = parameters,
            protocol_version = protocolVersion,
            client_name = clientName,
            client_version = clientVersion
        });
    public JsonElement ClientNotification(string method, JsonElement parameters) =>
        _client.Call("mcp.client.notification", new { method, @params = parameters });
    public JsonElement ClientResult(JsonElement response, JsonElement? expectedId = null)
    {
        var request = new Dictionary<string, object?> { ["response"] = response };
        if (expectedId.HasValue) request["expected_id"] = expectedId.Value;
        return _client.Call("mcp.client.result", request);
    }
    public JsonElement RouteResponse(string responseJson) => _client.Call("mcp.client.route_response", new { response_json = responseJson });
    public IReadOnlyList<JsonElement> Tools(JsonElement result) => ReadArray(_client.Call("mcp.client.tools", new { result }).GetProperty("tools"));
    public IReadOnlyList<JsonElement> Catalog(JsonElement result, string kind) => ReadArray(_client.Call("mcp.client.catalog", new { result, kind }).GetProperty("items"));
    public JsonElement CatalogPage(JsonElement result, string kind) => _client.Call("mcp.client.catalog_page", new { result, kind });
    public bool ShouldContinueCatalog(string? nextCursor, IReadOnlyList<string> seenCursors, int pagesReturned) =>
        _client.Call("mcp.client.catalog_continue", new { next_cursor = nextCursor, seen_cursors = seenCursors, pages_returned = pagesReturned })
            .GetProperty("continue").GetBoolean();
    public string ToolText(JsonElement result) => _client.Call("mcp.client.tool_text", new { result }).GetProperty("text").GetString() ?? "";
    public JsonElement ServerDispatch(JsonElement request, IReadOnlyList<JsonElement>? tools = null,
        IReadOnlyList<JsonElement>? resources = null, IReadOnlyList<JsonElement>? resourceTemplates = null,
        IReadOnlyList<JsonElement>? prompts = null, string? instructions = null, string? serverName = null,
        string? serverVersion = null)
    {
        var payload = new Dictionary<string, object?>
        {
            ["request"] = request,
            ["tools"] = tools ?? [],
            ["resources"] = resources ?? [],
            ["resource_templates"] = resourceTemplates ?? [],
            ["prompts"] = prompts ?? [],
        };
        if (serverName is not null) payload["server_name"] = serverName;
        if (instructions is not null) payload["instructions"] = instructions;
        if (serverVersion is not null) payload["server_version"] = serverVersion;
        return _client.Call("mcp.server.dispatch", payload);
    }
    internal JsonElement ServerDispatchRaw(string request, string? serverName = null, string? serverVersion = null)
    {
        var payload = new Dictionary<string, object?> { ["request"] = request };
        if (serverName is not null) payload["server_name"] = serverName;
        if (serverVersion is not null) payload["server_version"] = serverVersion;
        return _client.Call("mcp.server.dispatch", payload);
    }
    public JsonElement CompleteTool(JsonElement id, string text, bool isError = false, bool modern = false) =>
        _client.Call("mcp.server.complete_tool", new { id, text, is_error = isError, modern });
    public JsonElement CompleteToolResult(JsonElement id, JsonElement toolResult,
        JsonElement? outputSchema = null, bool isError = false, bool modern = false,
        string? serverName = null, string? serverVersion = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["id"] = id,
            ["tool_result"] = toolResult,
            ["is_error"] = isError,
            ["modern"] = modern,
        };
        if (serverName is not null) request["server_name"] = serverName;
        if (outputSchema.HasValue) request["output_schema"] = outputSchema.Value;
        if (serverVersion is not null) request["server_version"] = serverVersion;
        return _client.Call("mcp.server.complete_tool", request);
    }
    public JsonElement CompleteToolValue(JsonElement id, JsonElement toolValue,
        JsonElement? outputSchema = null, bool isError = false, bool modern = false,
        string? serverName = null, string? serverVersion = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["id"] = id,
            ["tool_value"] = toolValue,
            ["is_error"] = isError,
            ["modern"] = modern,
        };
        if (serverName is not null) request["server_name"] = serverName;
        if (outputSchema.HasValue) request["output_schema"] = outputSchema.Value;
        if (serverVersion is not null) request["server_version"] = serverVersion;
        return _client.Call("mcp.server.complete_tool", request);
    }
    internal JsonElement CompleteToolError(JsonElement id, string kind, string message,
        bool modern, string? serverName = null, string? serverVersion = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["id"] = id,
            ["tool_error"] = new { kind, message },
            ["modern"] = modern,
        };
        if (serverName is not null) request["server_name"] = serverName;
        if (serverVersion is not null) request["server_version"] = serverVersion;
        return _client.Call("mcp.server.complete_tool", request);
    }
    public JsonElement CompleteResult(JsonElement id, JsonElement result, string kind = "generic", bool modern = false,
        string? resourceUri = null, string? promptDescription = null, bool cacheable = false,
        string? serverName = null, string? serverVersion = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["id"] = id,
            ["result"] = result,
            ["kind"] = kind,
            ["modern"] = modern,
            ["cacheable"] = cacheable,
        };
        if (serverName is not null) request["server_name"] = serverName;
        if (resourceUri is not null) request["resource_uri"] = resourceUri;
        if (promptDescription is not null) request["prompt_description"] = promptDescription;
        if (serverVersion is not null) request["server_version"] = serverVersion;
        return _client.Call("mcp.server.complete_result", request);
    }
    public JsonElement ServerError(JsonElement id, int code, string message) => _client.Call("mcp.server.error", new { id, code, message });
    internal JsonElement CallbackError(JsonElement id, string failureKind) =>
        _client.Call("mcp.server.error", new { id, failure_kind = failureKind });

    private static IReadOnlyList<JsonElement> ReadArray(JsonElement values) =>
        values.EnumerateArray().Select(value => value.Clone()).ToArray();
}
