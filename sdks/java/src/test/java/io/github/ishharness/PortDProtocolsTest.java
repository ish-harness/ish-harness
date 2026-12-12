package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Ports of the MCP / A2A / ACP / AG-UI protocol slices of the old shared-operations test, issued through the Rust operations the
 * old hand-written protocol classes forwarded to. */
class PortDProtocolsTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static ObjectNode payload(Object... keyValues) {
    Map<String, Object> map = new LinkedHashMap<>();
    for (int i = 0; i < keyValues.length; i += 2) map.put((String) keyValues[i], keyValues[i + 1]);
    return MAPPER.valueToTree(map);
  }

  @Test
  void aguiEventSseEncodingAndTimestampsComeFromRustTest() {
    try (var ish = IshClient.load()) {
      var data = MAPPER.getNodeFactory().textNode("Analyzing query requirements...");
      double timestamp = ish.invoke("agui.event.validate", payload("event_type", "thought", "data", data, "timestamp", 1.25)).path("timestamp").asDouble();
      assertEquals(1.25, timestamp);
      assertEquals("event: thought\n"
          + "data: {\"event_type\": \"thought\", \"data\": \"Analyzing query requirements...\", \"timestamp\": 1.25}\n\n",
          ish.invoke("agui.event.sse", payload("event_type", "thought", "data", data, "timestamp", timestamp)).path("sse").asText());
      double defaulted = ish.invoke("agui.event.validate", payload("event_type", "status", "data", "ready")).path("timestamp").asDouble();
      assertTrue(Double.isFinite(defaulted) && defaulted > 0);
    }
  }

  @Test
  void mcpClientRequestAndServerCompletionSemanticsComeFromRustTest() throws Exception {
    try (var ish = IshClient.load()) {
      JsonNode request = ish.invoke("mcp.client.request", payload("id", 7, "method", "tools/list", "params", payload()));
      assertEquals("tools/list", request.path("method").asText());
      JsonNode id = request.path("id");
      JsonNode legacy = ish.invoke("mcp.server.complete_result", payload("id", id, "result", payload()));
      JsonNode modern = ish.invoke("mcp.server.complete_result", payload("id", id, "result", payload(), "result_type", "generic", "modern", true));
      assertFalse(legacy.path("result").has("resultType"), legacy.toString());
      assertEquals("complete", modern.path("result").path("resultType").asText(), modern.toString());

      assertFalse(ish.invoke("mcp.server.complete_tool", payload("id", id, "text", "ok")).path("result").has("resultType"));
      assertFalse(ish.invoke("mcp.server.complete_tool", payload("id", id, "tool_result", MAPPER.readTree("{\"content\":[]}"))).path("result").has("resultType"));

      JsonNode schema = MAPPER.readTree("{\"type\":\"object\",\"properties\":{\"count\":{\"type\":\"integer\"}},\"required\":[\"count\"]}");
      JsonNode valid = MAPPER.readTree("{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"count\\\":2}\"}],\"structuredContent\":{\"count\":2}}");
      JsonNode invalid = MAPPER.readTree("{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"count\\\":\\\"two\\\"}\"}],\"structuredContent\":{\"count\":\"two\"}}");
      assertFalse(ish.invoke("mcp.server.complete_tool", payload("id", id, "tool_result", valid, "output_schema", schema, "modern", true,
          "server_name", "ish-mcp-server", "server_version", "1.0")).path("result").path("isError").asBoolean());
      assertTrue(ish.invoke("mcp.server.complete_tool", payload("id", id, "tool_result", invalid, "output_schema", schema, "modern", true,
          "server_name", "ish-mcp-server", "server_version", "1.0")).path("result").path("isError").asBoolean());
    }
  }

  @Test
  void mcpClientCatalogPagingComesFromRustTest() {
    try (var ish = IshClient.load()) {
      JsonNode page = ish.invoke("mcp.client.catalog_page", payload("kind", "tools",
          "result", payload("tools", List.of(payload("name", "lookup")), "nextCursor", "cursor-1")));
      assertEquals("cursor-1", page.path("next_cursor").asText(), page.toString());
      assertTrue(ish.invoke("mcp.client.catalog_continue", payload("next_cursor", "cursor-1", "seen_cursors", List.of(), "pages_returned", 1)).path("continue").asBoolean());
    }
  }

  @Test
  void mcpServerDispatchServesToolsListFromTheSuppliedCatalogTest() {
    try (var ish = IshClient.load()) {
      var tool = payload("name", "increment", "description", "", "inputSchema", payload("type", "object"));
      JsonNode response = ish.invoke("mcp.server.dispatch", payload(
          "request", payload("jsonrpc", "2.0", "id", 26, "method", "tools/list"),
          "tools", List.of(tool), "resources", List.of(), "resource_templates", List.of(), "prompts", List.of(),
          "server_name", "example", "server_version", "2.0.0"));
      JsonNode body = response.has("response") ? response.path("response") : response;
      assertEquals("increment", body.path("result").path("tools").get(0).path("name").asText(), response.toString());
    }
  }

  @Test
  void a2aRouterRecordsRoutedMessagesInRustHistoryTest() {
    try (var ish = IshClient.load()) {
      String router = ish.invoke("a2a.create", payload()).path("handle").asText();
      ish.invoke("a2a.endpoint.register", payload("handle", router, "name", "worker"));
      JsonNode message = ish.invoke("a2a.message.create", payload("handle", router, "sender", "client", "recipient", "worker",
          "action", "delegate", "payload", payload("task", "review"))).path("message");
      assertEquals("worker", message.path("recipient").asText());
      JsonNode route = ish.invoke("a2a.message.route", payload("handle", router, "message", message));
      assertNotNull(route);
      assertEquals(1, ish.invoke("a2a.history", payload("handle", router)).path("messages").size());
      ish.invoke("a2a.clear", payload("handle", router));
      assertEquals(0, ish.invoke("a2a.history", payload("handle", router)).path("messages").size());
    }
  }

  @Test
  void acpSessionLifecycleAndPromptTurnAreStateMachinedInRustTest() {
    try (var ish = IshClient.load()) {
      String acp = ish.invoke("acp.create", payload()).path("handle").asText();
      JsonNode initialize = ish.invoke("acp.handle_rpc", payload("handle", acp, "request", "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}"));
      assertTrue(initialize.path("response").path("result").path("capabilities").path("sessions").asBoolean(), initialize.toString());
      JsonNode created = ish.invoke("acp.handle_rpc", payload("handle", acp, "request", "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\"}"));
      String sessionId = created.path("response").path("result").path("sessionId").asText();
      assertFalse(sessionId.isBlank(), created.toString());
      JsonNode dispatch = ish.invoke("acp.handle_rpc", payload("handle", acp, "request",
          "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"" + sessionId + "\",\"prompt\":\"check build\"}}"));
      assertTrue(dispatch.path("needs_agent_prompt").asBoolean(), dispatch.toString());
      assertEquals("check build", dispatch.path("prompt").asText());
      JsonNode response = ish.invoke("acp.complete_turn", payload("id", dispatch.path("id"), "response", "handled: " + dispatch.path("prompt").asText(),
          "session_id", dispatch.path("session_id")));
      assertEquals("handled: check build", response.path("result").path("response").asText(), response.toString());
      assertEquals("ready", ish.invoke("acp.session_status", payload("handle", acp, "session_id", sessionId)).path("status").asText());
    }
  }
}
