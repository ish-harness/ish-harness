package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.nio.file.Path;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** Ported from OpsCoverageProtocolsTest: MCP and evaluation helpers whose answers Rust owns. */
class PortFProtocolsTest {
  private static final ObjectMapper JSON = new ObjectMapper();

  private static JsonNode parse(String json) {
    try {
      return JSON.readTree(json);
    } catch (Exception e) {
      throw new IllegalStateException(e);
    }
  }

  @Test
  void mcpClientAndServerHelpersAreRustOwned() {
    try (IshClient ish = IshClient.load()) {
      JsonNode notification = ish.invoke("mcp.client.notification",
          JSON.createObjectNode().put("method", "notifications/initialized").set("params", JSON.createObjectNode()));
      assertEquals("notifications/initialized", notification.path("method").asText());
      assertFalse(notification.has("id"));

      JsonNode listing = parse(
          "{\"tools\":[{\"name\":\"echo\",\"description\":\"Echo\",\"inputSchema\":{\"type\":\"object\"}}]}");
      JsonNode tools = ish.invoke("mcp.client.catalog",
          JSON.createObjectNode().put("kind", "tools").set("result", listing)).path("items");
      assertEquals(1, tools.size());
      assertEquals("echo", tools.get(0).path("name").asText());

      JsonNode result = parse("{\"content\":[{\"type\":\"text\",\"text\":\"hello\"}]}");
      assertEquals("hello",
          ish.invoke("mcp.client.tool_text", JSON.createObjectNode().set("result", result)).path("text").asText());

      JsonNode routed = ish.invoke("mcp.client.route_response",
          JSON.createObjectNode().put("response_json", "{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"ok\":true}}"));
      assertEquals(3, routed.path("id").asInt());

      JsonNode error = ish.invoke("mcp.server.error", JSON.createObjectNode()
          .put("code", -32601).put("message", "no such method").set("id", JSON.getNodeFactory().numberNode(9)));
      assertEquals(9, error.path("id").asInt());
      assertEquals(-32601, error.path("error").path("code").asInt());
      assertEquals("no such method", error.path("error").path("message").asText());
    }
  }

  @Test
  void evaluationAssertAggregateAndValidateAreRustOwned(@TempDir Path dir) {
    try (IshClient ish = IshClient.load()) {
      Ops ops = ish.ops();
      EvaluationClient evaluation = new EvaluationClient(ops);
      JsonNode pass = ish.invoke("eval.assert",
          parse("{\"content\":\"hello world\",\"expected_output_contains\":\"hello\"}"));
      JsonNode fail = ish.invoke("eval.assert",
          parse("{\"content\":\"nope\",\"expected_output_contains\":\"hello\"}"));
      assertTrue(pass.path("passed").asBoolean());
      assertFalse(fail.path("passed").asBoolean());

      JsonNode summary = ish.invoke("eval.aggregate", parse("{\"results\":["
          + "{\"cost_usd\":0.0,\"duration_ms\":0.0,\"failure_reasons\":[],\"output\":\"ok\","
          + "\"passed\":true,\"tokens\":0,\"tools_called\":[],\"turns\":0},"
          + "{\"cost_usd\":0.0,\"duration_ms\":0.0,\"failure_reasons\":[\"x\"],\"output\":\"bad\","
          + "\"passed\":false,\"tokens\":0,\"tools_called\":[],\"turns\":0}]}"));
      assertEquals(2, summary.path("total").asInt());
      assertEquals(1, summary.path("passed").asInt());

      JsonNode normalized = ish.invoke("eval.validate_cases",
          parse("{\"cases\":[{\"input\":\"hi\",\"id\":\"a\"},{\"input\":\"yo\",\"id\":\"b\"}]}")).path("cases");
      assertEquals(2, normalized.size());
      assertEquals("a", normalized.get(0).path("id").asText());
      assertEquals("b", normalized.get(1).path("id").asText());

      String handle = ops.persistenceCreate(
          PersistenceCreateRequest.builder().path(dir.resolve("eval.sqlite").toString()).build()).handle();
      ObjectNode claim = JSON.createObjectNode().put("handle", handle).put("run_id", "run-1");
      ish.invoke("eval.run.claim", claim);
      assertTrue(ish.invoke("eval.run.release", claim).path("released").asBoolean());
      assertFalse(ish.invoke("eval.run.release", claim).path("released").asBoolean());
      ops.handleClose(HandleCloseRequest.builder().handle(handle).build());
      assertNotNull(evaluation);
    }
  }
}
