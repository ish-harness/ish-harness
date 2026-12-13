// Protocols.java is TEST-HARNESS GLUE, not SDK code. Adapters over the generated typed handles (A2aHandle, AcpHandle,
// McpTransportHandle) and the generated McpServer / A2ARouter / ACPServer host classes, which call Rust with host handlers
// (ish_ffi_call_with_handlers); these classes only adapt them to the runner's CompletionStage-shaped API.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.*;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionStage;

final class AGUIEvent {
  private final double timestamp;

  AGUIEvent(IshClient client, String eventType, JsonNode data) {
    timestamp = J.translate(() -> J.node(client.aguiEventValidate(
        J.req(AguiEventValidateRequest.class, "event_type", eventType, "data", data)))).path("timestamp").asDouble();
  }

  double timestamp() {
    return timestamp;
  }
}

final class AgentProtocols {
  private AgentProtocols() {}

  /** The generated A2ARouter behind the runner's CompletionStage-shaped API. */
  static final class A2ARouter implements AutoCloseable {
    private final io.github.ishharness.A2ARouter router;

    A2ARouter(IshClient client) {
      this(client, null, null);
    }

    A2ARouter(IshClient client, Integer maxMessages) {
      this(client, maxMessages, null);
    }

    A2ARouter(IshClient client, Integer maxMessages, Long maxBytes) {
      router = J.translate(() -> new io.github.ishharness.A2ARouter(client, maxMessages == null ? null : maxMessages.longValue(), maxBytes));
    }

    void registerEndpoint(String name, java.util.function.Function<JsonNode, CompletionStage<JsonNode>> handler) {
      J.translate(() -> {
        router.registerEndpoint(name, args -> handler.apply(J.node(args)).toCompletableFuture().join());
        return null;
      });
    }

    /** Rust creates and routes; a dispatched message is answered by the endpoint, otherwise Rust's route answer is the result. */
    CompletionStage<JsonNode> request(String sender, String recipient, String action, Object payload) {
      return CompletableFuture.completedFuture(J.translate(() -> {
        Map<String, Object> message = router.createMessage(sender, recipient, action, payload, null);
        A2aMessageSendResponse sent = router.send(message);
        return sent.status() == A2aMessageSendResponseStatus.DISPATCHED ? J.node(sent.result()) : J.node(sent);
      }));
    }

    List<JsonNode> history(String correlationId, Integer limit) {
      return EventBus.list(J.translate(() -> J.node(router.history(correlationId, limit == null ? null : limit.longValue()))));
    }

    @Override
    public void close() {
      router.close();
    }
  }

  /** The generated ACPServer behind the runner's CompletionStage-shaped API. */
  static final class ACPServer implements AutoCloseable {
    private final io.github.ishharness.ACPServer server;

    ACPServer(IshClient client, java.util.function.Function<String, CompletionStage<String>> runAgent) {
      server = J.translate(() -> new io.github.ishharness.ACPServer(client));
      server.setRunner((prompt, session) -> runAgent.apply(prompt).toCompletableFuture().join());
    }

    CompletionStage<JsonNode> handleMessage(String line) {
      return CompletableFuture.completedFuture(J.translate(() -> J.node(server.handleRPC(line))));
    }

    String sessionStatus(String sessionId) {
      return J.translate(() -> server.sessionStatus(sessionId));
    }

    @Override
    public void close() {
      server.close();
    }
  }
}

/** The generated McpServer behind the runner's API. Tools only: the runner serves no resources or prompts. */
final class McpServer {
  @FunctionalInterface
  interface Handler {
    CompletionStage<JsonNode> handle(JsonNode arguments) throws Exception;
  }

  record Tool(String name, Handler handler, String description, JsonNode inputSchema, JsonNode outputSchema) {}

  private final io.github.ishharness.McpServer server;

  McpServer(IshClient client, List<Tool> tools, List<?> resources, List<?> templates, List<?> prompts, String name, String version, Object a, Object b) {
    server = new io.github.ishharness.McpServer(client, name, version);
    for (Tool tool : tools) {
      Map<String, Object> item = new LinkedHashMap<>();
      item.put("name", tool.name());
      if (tool.description() != null) item.put("description", tool.description());
      if (tool.inputSchema() != null) item.put("inputSchema", tool.inputSchema());
      if (tool.outputSchema() != null) item.put("outputSchema", tool.outputSchema());
      server.addTool(item, args -> tool.handler().handle(J.node(args)).toCompletableFuture().join());
    }
  }

  CompletionStage<JsonNode> handleRequest(JsonNode request) {
    return CompletableFuture.completedFuture(J.translate(() -> J.nodeOrNull(server.handleRequest(request))));
  }
}

final class McpTransportClient implements AutoCloseable {
  private final IshClient client;
  private final String handle;
  private boolean closed;

  private McpTransportClient(IshClient client, String handle) {
    this.client = client;
    this.handle = handle;
  }

  static McpTransportClient stdio(IshClient client, List<String> command, Object ignoredEnvironment, Object ignoredDirectory, Double timeout) {
    return new McpTransportClient(client, J.translate(() -> client.mcpTransportStartStdio(
        J.req(McpTransportStartStdioRequest.class, "command", command, "timeout", timeout))).handle());
  }

  static McpTransportClient http(IshClient client, String url, Map<String, String> headers, Double timeout) {
    return new McpTransportClient(client, J.translate(() -> client.mcpTransportStartHttp(
        J.req(McpTransportStartHttpRequest.class, "url", url, "headers", headers, "timeout", timeout))).handle());
  }

  private JsonNode call(String action, Object params) {
    return J.translate(() -> J.node(client.mcpTransportCall(J.req(McpTransportCallRequest.class, "handle", handle, "action", action, "params", params))));
  }

  List<JsonNode> listTools() {
    return EventBus.list(call("list_tools", null).path("tools"));
  }

  String callTool(String name, JsonNode arguments) {
    return call("call_tool", Map.of("name", name, "arguments", arguments)).path("text").asText();
  }

  JsonNode request(String method, JsonNode params) {
    Map<String, Object> body = new LinkedHashMap<>();
    body.put("method", method);
    if (params != null) body.put("params", params);
    return call("request", body).path("result");
  }

  void notify(String method, JsonNode params) {
    J.translate(() -> client.mcpTransportNotify(J.req(McpTransportNotifyRequest.class, "handle", handle, "method", method, "params", params)));
  }

  @Override
  public void close() {
    if (closed) return;
    closed = true;
    client.invoke("handle.close", Map.of("handle", handle));
  }
}

/** The protocol probes every runner takes through its SDK's McpServer and A2ARouter (cases.json
 * mcp_acp_a2a_agui_portable_adapters): first-registration-wins duplicate tool names, the MCP stdio loop and the A2A send
 * response. */
final class ProtocolHostProbes {
  /** CRLF framing, a blank line, a malformed line, a notification and a final line without a newline. */
  static final String STDIO_INPUT = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\r\n\n{bad\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"dup\",\"arguments\":{}}}";

  private ProtocolHostProbes() {}

  static Map<String, Object> run(IshClient client) throws Exception {
    var server = new io.github.ishharness.McpServer(client);
    for (String description : List.of("first", "second")) {
      server.addTool(Map.of("name", "dup", "description", description, "inputSchema", Map.of("type", "object")), args -> description);
    }
    JsonNode listed = J.node(server.handleRequest(Map.of("jsonrpc", "2.0", "id", 1, "method", "tools/list")));
    JsonNode called = J.node(server.handleRequest(Map.of("jsonrpc", "2.0", "id", 2, "method", "tools/call", "params", Map.of("name", "dup", "arguments", Map.of()))));
    List<Object> descriptions = new ArrayList<>();
    listed.path("result").path("tools").forEach(tool -> descriptions.add(tool.path("description").asText()));
    var output = new java.io.ByteArrayOutputStream();
    long handled = server.serveStdio(new java.io.ByteArrayInputStream(STDIO_INPUT.getBytes(java.nio.charset.StandardCharsets.UTF_8)), output);
    var asyncOutput = new java.io.ByteArrayOutputStream();
    long asyncHandled = server.serveStdioAsync(new java.io.ByteArrayInputStream(STDIO_INPUT.getBytes(java.nio.charset.StandardCharsets.UTF_8)), asyncOutput).get();
    List<Object> responses = new ArrayList<>();
    for (String line : output.toString(java.nio.charset.StandardCharsets.UTF_8).split("\n")) {
      if (!line.isEmpty()) responses.add(J.JSON.readTree(line));
    }
    List<Object> asyncResponses = new ArrayList<>();
    for (String line : asyncOutput.toString(java.nio.charset.StandardCharsets.UTF_8).split("\n")) {
      if (!line.isEmpty()) asyncResponses.add(J.JSON.readTree(line));
    }
    Map<String, Object> out = new LinkedHashMap<>();
    out.put("mcp_duplicate_tools", Map.of("listed", descriptions, "called", called.path("result").path("content").get(0).path("text").asText()));
    out.put("mcp_stdio", Map.of("handled", handled, "responses", responses));
    out.put("mcp_stdio_async", Map.of("handled", asyncHandled, "responses", asyncResponses));
    try (var router = new io.github.ishharness.A2ARouter(client)) {
      router.registerEndpoint("worker", args -> "received: " + ((Map<?, ?>) args.get("payload")).get("task"));
      out.put("a2a_send_response", J.node(router.request("client", "worker", "delegate", Map.of("task", "review"))));
    }
    return out;
  }
}
