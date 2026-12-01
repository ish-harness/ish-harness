package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Rust-owned stdio/HTTP MCP client transport. */
public final class McpTransportClient implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  private McpTransportClient(IshClient client, String handle) {
    this.client = client;
    this.handle = handle;
  }

  public static McpTransportClient stdio(
      IshClient client,
      List<String> command,
      String cwd,
      Map<String, String> env,
      double timeoutSeconds) {
    return stdioWithTimeout(client, command, cwd, env, timeoutSeconds, null, null);
  }

  public static McpTransportClient stdio(
      IshClient client,
      List<String> command,
      String cwd,
      Map<String, String> env,
      double timeoutSeconds,
      String clientName,
      String clientVersion) {
    return stdioWithTimeout(client, command, cwd, env, timeoutSeconds, clientName, clientVersion);
  }

  private static McpTransportClient stdioWithTimeout(
      IshClient client,
      List<String> command,
      String cwd,
      Map<String, String> env,
      Double timeoutSeconds,
      String clientName,
      String clientVersion) {
    Objects.requireNonNull(client, "client");
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("command", command);
    payload.put("timeout", timeoutSeconds);
    if (cwd != null) payload.put("cwd", cwd);
    if (env != null) payload.put("env", env);
    if (clientName != null) payload.put("client_name", clientName);
    if (clientVersion != null) payload.put("client_version", clientVersion);
    return new McpTransportClient(
        client,
        client
            .invoke("mcp.transport.start_stdio", JSON.valueToTree(payload))
            .path("handle")
            .asText());
  }

  public static McpTransportClient stdio(IshClient client, List<String> command) {
    return stdioWithTimeout(client, command, null, null, null, null, null);
  }

  public static McpTransportClient http(
      IshClient client, String url, Map<String, String> headers, double timeoutSeconds) {
    return httpWithTimeout(client, url, headers, timeoutSeconds, null, null);
  }

  public static McpTransportClient http(
      IshClient client,
      String url,
      Map<String, String> headers,
      double timeoutSeconds,
      String clientName,
      String clientVersion) {
    return httpWithTimeout(client, url, headers, timeoutSeconds, clientName, clientVersion);
  }

  private static McpTransportClient httpWithTimeout(
      IshClient client,
      String url,
      Map<String, String> headers,
      Double timeoutSeconds,
      String clientName,
      String clientVersion) {
    Objects.requireNonNull(client, "client");
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("url", url);
    payload.put("timeout", timeoutSeconds);
    if (headers != null) payload.put("headers", headers);
    if (clientName != null) payload.put("client_name", clientName);
    if (clientVersion != null) payload.put("client_version", clientVersion);
    return new McpTransportClient(
        client,
        client
            .invoke("mcp.transport.start_http", JSON.valueToTree(payload))
            .path("handle")
            .asText());
  }

  public static McpTransportClient http(IshClient client, String url) {
    return httpWithTimeout(client, url, null, null, null, null);
  }

  public List<JsonNode> listTools() {
    return list(call("list_tools", Map.of()).path("tools"));
  }

  public String callTool(String name, JsonNode arguments) {
    return call("call_tool", Map.of("name", name, "arguments", arguments)).path("text").asText();
  }

  public List<JsonNode> listResources() {
    return list(call("list_resources", Map.of()).path("resources"));
  }

  public JsonNode readResource(String uri) {
    return call("read_resource", Map.of("uri", uri)).path("resource").deepCopy();
  }

  public List<JsonNode> listPrompts() {
    return list(call("list_prompts", Map.of()).path("prompts"));
  }

  public JsonNode getPrompt(String name, JsonNode arguments) {
    Map<String, Object> params = new LinkedHashMap<>();
    params.put("name", name);
    if (arguments != null && !arguments.isNull()) params.put("arguments", arguments);
    return call("get_prompt", params).path("prompt").deepCopy();
  }

  public JsonNode request(String method, JsonNode params) {
    Map<String, Object> request = new LinkedHashMap<>();
    request.put("method", method);
    if (params != null && !params.isNull()) request.put("params", params);
    return call("request", request).path("result").deepCopy();
  }

  public void notify(String method, JsonNode params) {
    ensureOpen();
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("method", method);
    if (params != null && !params.isNull()) payload.put("params", params);
    client.invoke("mcp.transport.notify", JSON.valueToTree(payload));
  }

  @Override
  public void close() {
    if (closed) return;
    client.invoke("mcp.transport.close", JSON.valueToTree(Map.of("handle", handle)));
    closed = true;
  }

  private JsonNode call(String action, Object params) {
    ensureOpen();
    return client.invoke(
        "mcp.transport.call",
        JSON.valueToTree(Map.of("handle", handle, "action", action, "params", params)));
  }

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("MCP transport client is closed");
  }

  private List<JsonNode> list(JsonNode array) {
    ArrayList<JsonNode> values = new ArrayList<>();
    array.forEach(value -> values.add(value.deepCopy()));
    return List.copyOf(values);
  }
}
