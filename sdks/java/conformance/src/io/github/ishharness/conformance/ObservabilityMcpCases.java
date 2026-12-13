// ObservabilityMcpCases.java is TEST-HARNESS GLUE: the MetricsInterceptor, OTelInterceptor, McpClient and McpToolSet
// facade conformance cases run through the generated facades. It decides nothing.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.core.type.TypeReference;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Set;

final class ObservabilityMcpCases {
  static final Set<String> KINDS = Set.of("metrics_interceptor_facade", "otel_interceptor_facade", "mcp_client_facade",
      "mcp_tool_set_facade", "model_providers_facade");

  private ObservabilityMcpCases() {}

  private static <T> T req(Class<T> type, String json) {
    try {
      return J.JSON.readValue(json, type);
    } catch (Exception error) {
      throw new IllegalArgumentException("bad request literal " + json, error);
    }
  }

  private static String code(Runnable action) {
    try {
      action.run();
      return null;
    } catch (IshException error) {
      return error.code();
    }
  }

  private static boolean rejected(Runnable action) {
    try {
      action.run();
      return false;
    } catch (IshException error) {
      return true;
    }
  }

  private static List<String> lifecycleRequests(JsonNode testCase) {
    List<String> out = new ArrayList<>();
    testCase.path("lifecycle_requests").forEach(item -> out.add(item.toString()));
    return out;
  }

  private static List<String> mcpCommand() throws Exception {
    return J.JSON.readValue(System.getenv("ISH_CONFORMANCE_MCP_SERVER_COMMAND"), new TypeReference<List<String>>() {});
  }

  private static ArrayNode column(List<?> rows, String field) {
    ArrayNode out = J.JSON.createArrayNode();
    rows.forEach(row -> out.add(J.node(row).get(field)));
    return out;
  }

  static JsonNode run(IshClient client, JsonNode testCase) throws Exception {
    IshClient ops = client;
    String kind = testCase.path("kind").asText();
    return switch (kind) {
      case "metrics_interceptor_facade" -> metrics(ops, testCase);
      case "otel_interceptor_facade" -> otel(ops, testCase);
      case "mcp_client_facade" -> mcpClient(ops);
      case "mcp_tool_set_facade" -> toolSet(ops);
      case "model_providers_facade" -> providers(ops);
      default -> throw new IllegalArgumentException("not an observability or MCP facade case kind: " + kind);
    };
  }

  // ModelProviders: per-provider constructors and resolve, all resolved and validated by Rust (model.config).
  private static JsonNode providers(IshClient ops) {
    var providers = new ModelProviders(ops);
    ObjectNode out = J.JSON.createObjectNode();
    out.set("anthropic", J.node(providers.anthropic(ModelConfigRequest.builder().model("claude-sonnet-4-5").maxOutputTokens(256L).build())));
    out.set("gemini", J.node(providers.gemini(ModelConfigRequest.builder().model("gemini-2.5-flash").temperature(0.5).build())));
    out.set("openai_chat", J.node(providers.openaiChat(ModelConfigRequest.builder().model("gpt-4.1-mini").retryAttempts(2L).build())));
    out.set("openai_responses", J.node(providers.openaiResponses(ModelConfigRequest.builder().model("gpt-4.1").store(false).build())));
    out.set("openai_compatible", J.node(providers.openaiCompatible(
        ModelConfigRequest.builder().model("llama3").baseUrl("http://localhost:11434/v1").build())));
    out.set("resolved_anthropic", J.node(providers.resolve(ModelConfigRequest.builder().model("claude-3-5-haiku").build())));
    out.set("resolved_gemini", J.node(providers.resolve(ModelConfigRequest.builder().model("gemini-2.0-flash").build())));
    out.put("missing_base_url_code", code(() -> providers.openaiCompatible(ModelConfigRequest.builder().model("llama3").build())));
    out.put("missing_model_code", code(() -> providers.resolve()));
    return out;
  }

  private static JsonNode metrics(IshClient ops, JsonNode testCase) {
    var metrics = new io.github.ishharness.MetricsInterceptor(ops);
    for (String request : lifecycleRequests(testCase)) {
      metrics.onLifecycle(req(MetricsOnLifecycleRequest.class, "{\"handle\":\"\",\"request\":" + request + "}"));
    }
    metrics.recordCall(J.req(MetricsRecordCallRequest.class, "entity_type", "model", "duration_ms", 2.5));
    metrics.recordError();
    JsonNode observer = J.node(metrics.observer(req(MetricsObserverRequest.class,
        "{\"handle\":\"\",\"events\":[\"after_model\"],\"entity_types\":[\"model\"]}")));
    List<String> keys = new ArrayList<>();
    J.node(metrics.observer()).fieldNames().forEachRemaining(keys::add);
    keys.sort(String::compareTo);
    ObjectNode out = J.JSON.createObjectNode();
    out.set("snapshot", J.node(metrics.snapshot()));
    out.set("metrics", J.node(metrics.metrics()));
    out.set("call_counts", J.node(metrics.callCounts()));
    out.put("errors_count", metrics.errorsCount());
    out.put("total_duration_ms", metrics.totalDurationMs());
    out.set("observer_kind", observer.get("kind"));
    out.set("observer_events", observer.get("events"));
    out.set("observer_entity_types", observer.get("entity_types"));
    out.put("observer_handle_matches", observer.path("handle").asText().equals(metrics.handle()));
    out.set("unfiltered_observer_keys", J.node(keys));
    metrics.close();
    out.put("closed_rejected", rejected(metrics::snapshot));
    return out;
  }

  private static JsonNode otel(IshClient ops, JsonNode testCase) {
    try (var exporter = new io.github.ishharness.OTelInterceptor(ops, J.req(OtelExporterCreateRequest.class,
            "service_name", "conformance-otel-facade", "headers", Map.of("x-facade", "kept"), "trace_export_data", "full",
            "export_to_memory", true, "genai", true));
         var preset = new io.github.ishharness.OTelInterceptor(ops, J.req(OtelExporterCreateRequest.class,
            "preset", "langtrace", "api_key", "trace-token", "export_to_memory", true))) {
      for (String request : lifecycleRequests(testCase)) {
        exporter.onLifecycle(req(OtelExporterOnLifecycleRequest.class, "{\"handle\":\"\",\"request\":" + request + "}"));
      }
      JsonNode described = J.node(exporter.describe());
      JsonNode observer = J.node(exporter.observer(req(OtelExporterObserverRequest.class, "{\"handle\":\"\",\"entity_types\":[\"model\"]}")));
      ObjectNode out = J.JSON.createObjectNode();
      out.put("endpoint", exporter.endpoint());
      out.put("service_name", exporter.serviceName());
      out.put("trace_export_data", exporter.traceExportData());
      out.put("export_to_memory", exporter.exportToMemory());
      out.put("disabled", exporter.disabled());
      out.put("genai", exporter.genai());
      out.put("preset", exporter.preset());
      out.set("headers", J.node(exporter.headers()));
      out.set("describe_service_name", described.get("service_name"));
      out.set("describe_genai", described.get("genai"));
      out.set("describe_headers", described.get("headers"));
      out.put("exported_span_count", exporter.exportedSpans().size());
      out.set("observer_kind", observer.get("kind"));
      out.set("observer_entity_types", observer.get("entity_types"));
      out.put("observer_handle_matches", observer.path("handle").asText().equals(exporter.handle()));
      out.put("preset_name", preset.preset());
      out.put("preset_endpoint", preset.endpoint());
      out.set("preset_headers", J.node(preset.headers()));
      return out;
    }
  }

  private static JsonNode mcpClient(IshClient ops) throws Exception {
    List<String> command = mcpCommand();
    String url = System.getenv("ISH_CONFORMANCE_MOCK_URL") + "/mcp";
    String missing = code(() -> new McpClient(ops).close());
    String both = code(() -> new McpClient(ops, J.req(McpTransportStartRequest.class, "command", command, "url", url)).close());
    var mcp = new McpClient(ops, J.req(McpTransportStartRequest.class, "command", command, "timeout", 5.0));
    JsonNode prompt = J.node(mcp.getPrompt(req(McpTransportGetPromptRequest.class,
        "{\"handle\":\"\",\"name\":\"greet\",\"arguments\":{\"who\":\"ada\"}}")));
    ObjectNode out = J.JSON.createObjectNode();
    out.set("transport", J.node(mcp.transport()));
    out.set("tool_names", column(mcp.listTools(), "name"));
    out.put("tool_result", mcp.callTool(req(McpTransportCallToolRequest.class, "{\"handle\":\"\",\"name\":\"echo\",\"arguments\":{\"value\":3}}")));
    out.set("resource_uris", column(mcp.listResources(), "uri"));
    out.set("resource_text", J.node(mcp.readResource(J.req(McpTransportReadResourceRequest.class, "uri", "memo://greeting")))
        .path("contents").path(0).get("text"));
    out.set("prompt_names", column(mcp.listPrompts(), "name"));
    out.set("prompt_text", prompt.path("messages").path(0).path("content").get("text"));
    out.put("request_pong", J.node(mcp.request(J.req(McpTransportRequestRequest.class, "method", "ping"))).path("pong").asBoolean(false));
    out.set("agent_tool_names", column(mcp.agentTools(), "name"));
    out.put("missing_transport_code", missing);
    out.put("both_transports_code", both);
    mcp.notify_(req(McpTransportNotifyRequest.class, "{\"handle\":\"\",\"method\":\"notifications/progress\",\"params\":{\"token\":\"facade\"}}"));
    mcp.close();
    out.put("closed_rejected", rejected(mcp::listTools));
    return out;
  }

  private static JsonNode toolSet(IshClient ops) throws Exception {
    List<String> command = mcpCommand();
    List<McpTransportAgentToolsResponseToolsItem> ownedTools;
    try (var owned = new McpToolSet(ops, J.req(McpTransportStartRequest.class, "command", command, "timeout", 5.0))) {
      ownedTools = owned.tools();
    }
    try (var mcp = new McpClient(ops, J.req(McpTransportStartRequest.class, "command", command, "timeout", 5.0))) {
      var borrowed = new McpToolSet(mcp);
      var borrowedTools = borrowed.tools();
      borrowed.close();
      ObjectNode out = J.JSON.createObjectNode();
      out.set("owned_tool_names", column(ownedTools, "name"));
      out.set("owned_required", J.node(ownedTools.get(0)).path("parameters").get("required"));
      out.set("borrowed_tool_names", column(borrowedTools, "name"));
      out.put("client_open_after_borrowed_close",
          J.node(mcp.request(J.req(McpTransportRequestRequest.class, "method", "ping"))).path("pong").asBoolean(false));
      return out;
    }
  }
}
