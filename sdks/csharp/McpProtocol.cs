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
    public string ToolText(JsonElement result) => _client.Call("mcp.client.tool_text", new { result }).GetProperty("text").GetString()!;
    public JsonElement ServerDispatch(JsonElement request, IReadOnlyList<JsonElement>? tools = null,
        IReadOnlyList<JsonElement>? resources = null, IReadOnlyList<JsonElement>? resourceTemplates = null,
        IReadOnlyList<JsonElement>? prompts = null, string? instructions = null, string? serverName = null,
        string? serverVersion = null)
        => _client.Call("mcp.server.dispatch", new
        {
            request,
            tools,
            resources,
            resource_templates = resourceTemplates,
            prompts,
            instructions,
            server_name = serverName,
            server_version = serverVersion,
        });
    internal JsonElement ServerDispatchRaw(string request, string? serverName = null, string? serverVersion = null)
    {
        var payload = new Dictionary<string, object?> { ["request"] = request };
        if (serverName is not null) payload["server_name"] = serverName;
        if (serverVersion is not null) payload["server_version"] = serverVersion;
        return _client.Call("mcp.server.dispatch", payload);
    }
    public JsonElement CompleteTool(JsonElement id, string text, bool? isError = null, bool? modern = null)
    {
        var request = new Dictionary<string, object?> { ["id"] = id, ["text"] = text };
        if (isError.HasValue) request["is_error"] = isError.Value;
        if (modern.HasValue) request["modern"] = modern.Value;
        return _client.Call("mcp.server.complete_tool", request);
    }
    public JsonElement CompleteToolResult(JsonElement id, JsonElement toolResult,
        JsonElement? outputSchema = null, bool? isError = null, bool? modern = null,
        string? serverName = null, string? serverVersion = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["id"] = id,
            ["tool_result"] = toolResult,
        };
        if (isError.HasValue) request["is_error"] = isError.Value;
        if (modern.HasValue) request["modern"] = modern.Value;
        if (serverName is not null) request["server_name"] = serverName;
        if (outputSchema.HasValue) request["output_schema"] = outputSchema.Value;
        if (serverVersion is not null) request["server_version"] = serverVersion;
        return _client.Call("mcp.server.complete_tool", request);
    }
    public JsonElement CompleteToolValue(JsonElement id, JsonElement toolValue,
        JsonElement? outputSchema = null, bool? isError = null, bool? modern = null,
        string? serverName = null, string? serverVersion = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["id"] = id,
            ["tool_value"] = toolValue,
        };
        if (isError.HasValue) request["is_error"] = isError.Value;
        if (modern.HasValue) request["modern"] = modern.Value;
        if (serverName is not null) request["server_name"] = serverName;
        if (outputSchema.HasValue) request["output_schema"] = outputSchema.Value;
        if (serverVersion is not null) request["server_version"] = serverVersion;
        return _client.Call("mcp.server.complete_tool", request);
    }
    internal JsonElement CompleteToolError(JsonElement id, string kind, string message,
        JsonElement? outputSchema = null, bool? modern = null,
        string? serverName = null, string? serverVersion = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["id"] = id,
            ["tool_error"] = new { kind, message },
        };
        if (outputSchema.HasValue) request["output_schema"] = outputSchema.Value;
        if (modern.HasValue) request["modern"] = modern.Value;
        if (serverName is not null) request["server_name"] = serverName;
        if (serverVersion is not null) request["server_version"] = serverVersion;
        return _client.Call("mcp.server.complete_tool", request);
    }
    public JsonElement CompleteResult(JsonElement id, JsonElement result, string? kind = null, bool? modern = null,
        string? resourceUri = null, string? promptDescription = null, bool? cacheable = null,
        string? serverName = null, string? serverVersion = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["id"] = id,
            ["result"] = result,
        };
        if (kind is not null) request["kind"] = kind;
        if (modern.HasValue) request["modern"] = modern.Value;
        if (cacheable.HasValue) request["cacheable"] = cacheable.Value;
        if (serverName is not null) request["server_name"] = serverName;
        if (resourceUri is not null) request["resource_uri"] = resourceUri;
        if (promptDescription is not null) request["prompt_description"] = promptDescription;
        if (serverVersion is not null) request["server_version"] = serverVersion;
        return _client.Call("mcp.server.complete_result", request);
    }
    internal JsonElement CompleteCallback(JsonElement action, JsonElement result, bool callbackError,
        string? callbackErrorMessage = null, string? serverName = null, string? serverVersion = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["id"] = action.GetProperty("id"),
            ["result"] = result,
            ["action"] = action,
            ["callback_error"] = callbackError,
            ["callback_error_message"] = callbackErrorMessage ?? string.Empty,
        };
        if (serverName is not null) request["server_name"] = serverName;
        if (serverVersion is not null) request["server_version"] = serverVersion;
        return _client.Call("mcp.server.complete_result", request);
    }
    public JsonElement ServerError(JsonElement id, int code, string message) => _client.Call("mcp.server.error", new { id, code, message });
    internal JsonElement CallbackError(JsonElement id, string failureKind) =>
        _client.Call("mcp.server.error", new { id, failure_kind = failureKind });
    private static IReadOnlyList<JsonElement> ReadArray(JsonElement values) =>
        values.EnumerateArray().Select(value => value.Clone()).ToArray();
}
