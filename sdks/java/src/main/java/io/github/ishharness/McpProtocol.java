package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/** Transport-independent MCP JSON-RPC helpers implemented by Rust. */
public final class McpProtocol {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;

  public McpProtocol(IshClient client) {
    this.client = client;
  }

  public JsonNode clientRequest(
      JsonNode id,
      String method,
      JsonNode params,
      String version,
      String name,
      String clientVersion) {
    Map<String, Object> request = new LinkedHashMap<>(Map.of("id", id, "method", method, "params", params));
    if (version != null) request.put("protocol_version", version);
    if (name != null) request.put("client_name", name);
    if (clientVersion != null) request.put("client_version", clientVersion);
    return call("mcp.client.request", request);
  }

  public JsonNode clientRequest(JsonNode id, String method, JsonNode params) {
    return clientRequest(id, method, params, null, null, null);
  }

  public JsonNode clientNotification(String method, JsonNode params) {
    return call("mcp.client.notification", Map.of("method", method, "params", params));
  }

  public JsonNode clientResult(JsonNode response, JsonNode expectedId) {
    if (expectedId == null) return call("mcp.client.result", Map.of("response", response));
    return call("mcp.client.result", Map.of("response", response, "expected_id", expectedId));
  }

  public JsonNode routeResponse(String responseJson) {
    return call("mcp.client.route_response", Map.of("response_json", responseJson));
  }

  public List<JsonNode> tools(JsonNode result) {
    return list(call("mcp.client.tools", Map.of("result", result)).path("tools"));
  }

  public List<JsonNode> catalog(JsonNode result, String kind) {
    return list(call("mcp.client.catalog", Map.of("result", result, "kind", kind)).path("items"));
  }

  public JsonNode catalogPage(JsonNode result, String kind) {
    return call("mcp.client.catalog_page", Map.of("result", result, "kind", kind));
  }

  public boolean shouldContinueCatalog(
      String nextCursor, List<String> seenCursors, int pagesReturned) {
    Map<String, Object> request = new LinkedHashMap<>(
        Map.of("seen_cursors", seenCursors, "pages_returned", pagesReturned));
    if (nextCursor != null) request.put("next_cursor", nextCursor);
    return call("mcp.client.catalog_continue", request).path("continue").asBoolean();
  }

  public String toolText(JsonNode result) {
    return call("mcp.client.tool_text", Map.of("result", result)).path("text").asText();
  }

  public JsonNode serverDispatch(
      JsonNode request,
      List<JsonNode> tools,
      List<JsonNode> resources,
      List<JsonNode> resourceTemplates,
      List<JsonNode> prompts,
      String instructions,
      String serverName) {
    return serverDispatch(
        request, tools, resources, resourceTemplates, prompts, instructions, serverName, null);
  }

  public JsonNode serverDispatch(
      JsonNode request,
      List<JsonNode> tools,
      List<JsonNode> resources,
      List<JsonNode> resourceTemplates,
      List<JsonNode> prompts,
      String instructions,
      String serverName,
      String serverVersion) {
    java.util.HashMap<String, Object> args = new java.util.HashMap<>();
    args.put("request", request);
    args.put("tools", tools);
    args.put("resources", resources);
    args.put("resource_templates", resourceTemplates);
    args.put("prompts", prompts);
    if (serverName != null) args.put("server_name", serverName);
    if (instructions != null) args.put("instructions", instructions);
    if (serverVersion != null) args.put("server_version", serverVersion);
    return call("mcp.server.dispatch", args);
  }

  public JsonNode serverDispatch(JsonNode request) {
    return call("mcp.server.dispatch", Map.of("request", request));
  }

  JsonNode serverDispatchRaw(String request, String serverName, String serverVersion) {
    java.util.HashMap<String, Object> args = new java.util.HashMap<>();
    args.put("request", request);
    if (serverName != null) args.put("server_name", serverName);
    if (serverVersion != null) args.put("server_version", serverVersion);
    return call("mcp.server.dispatch", args);
  }

  public JsonNode completeTool(JsonNode id, String text, boolean isError, boolean modern) {
    var args = JSON.createObjectNode();
    args.set("id", id);
    args.put("text", text);
    if (isError) args.put("is_error", true);
    if (modern) args.put("modern", true);
    return call("mcp.server.complete_tool", args);
  }

  public JsonNode completeTool(JsonNode id, String text) {
    return completeTool(id, text, false, false);
  }

  public JsonNode completeTool(JsonNode id, String text, boolean isError) {
    return completeTool(id, text, isError, false);
  }

  public JsonNode completeToolResult(
      JsonNode id,
      JsonNode toolResult,
      JsonNode outputSchema,
      boolean isError,
      boolean modern,
      String serverName,
      String serverVersion) {
    var args = JSON.createObjectNode();
    args.set("id", id.deepCopy());
    args.set("tool_result", toolResult.deepCopy());
    if (isError) args.put("is_error", true);
    if (modern) args.put("modern", true);
    if (serverName != null) args.put("server_name", serverName);
    if (outputSchema != null) args.set("output_schema", outputSchema.deepCopy());
    if (serverVersion != null) args.put("server_version", serverVersion);
    return call("mcp.server.complete_tool", args);
  }

  public JsonNode completeToolValue(
      JsonNode id,
      JsonNode toolValue,
      JsonNode outputSchema,
      boolean isError,
      boolean modern,
      String serverName,
      String serverVersion) {
    var args = JSON.createObjectNode();
    args.set("id", id.deepCopy());
    args.set("tool_value", toolValue.deepCopy());
    if (isError) args.put("is_error", true);
    if (modern) args.put("modern", true);
    if (serverName != null) args.put("server_name", serverName);
    if (outputSchema != null) args.set("output_schema", outputSchema.deepCopy());
    if (serverVersion != null) args.put("server_version", serverVersion);
    return call("mcp.server.complete_tool", args);
  }

  public JsonNode completeToolResult(JsonNode id, JsonNode toolResult) {
    return completeToolResult(id, toolResult, null, false, false, null, null);
  }

  public JsonNode completeToolResult(JsonNode id, JsonNode toolResult, JsonNode outputSchema) {
    return completeToolResult(id, toolResult, outputSchema, false, false, null, null);
  }

  public JsonNode completeResult(JsonNode id, JsonNode result, String kind, boolean modern) {
    return completeResult(id, result, kind, modern, null, null, false, null, null);
  }

  public JsonNode completeResult(JsonNode id, JsonNode result) {
    return completeResult(id, result, null, false);
  }

  public JsonNode completeResult(JsonNode id, JsonNode result, String kind) {
    return completeResult(id, result, kind, false);
  }

  public JsonNode completeResult(
      JsonNode id,
      JsonNode result,
      String kind,
      boolean modern,
      String resourceUri,
      String promptDescription,
      boolean cacheable,
      String serverName,
      String serverVersion) {
    var request = JSON.createObjectNode();
    request.set("id", id.deepCopy());
    request.set("result", result.deepCopy());
    if (kind != null && !kind.equals("generic")) request.put("kind", kind);
    if (modern) request.put("modern", true);
    if (cacheable) request.put("cacheable", true);
    if (serverName != null) request.put("server_name", serverName);
    if (resourceUri != null) request.put("resource_uri", resourceUri);
    if (promptDescription != null) request.put("prompt_description", promptDescription);
    if (serverVersion != null) request.put("server_version", serverVersion);
    return call("mcp.server.complete_result", request);
  }

  JsonNode completeCallback(
      JsonNode action, JsonNode result, String callbackError, String serverName, String serverVersion) {
    Map<String, Object> request = new LinkedHashMap<>();
    request.put("id", action.path("id"));
    request.put("result", result);
    request.put("action", action);
    request.put("callback_error", callbackError != null);
    request.put("callback_error_message", callbackError == null ? "" : callbackError);
    if (serverName != null) request.put("server_name", serverName);
    if (serverVersion != null) request.put("server_version", serverVersion);
    return call("mcp.server.complete_result", request);
  }

  public JsonNode serverError(JsonNode id, int code, String message) {
    return call("mcp.server.error", Map.of("id", id, "code", code, "message", message));
  }

  JsonNode callbackError(JsonNode id, String failureKind) {
    return call("mcp.server.error", Map.of("id", id, "failure_kind", failureKind));
  }

  private List<JsonNode> list(JsonNode array) {
    ArrayList<JsonNode> values = new ArrayList<>();
    array.forEach(value -> values.add(value.deepCopy()));
    return List.copyOf(values);
  }

  private JsonNode call(String operation, Object payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }
}
