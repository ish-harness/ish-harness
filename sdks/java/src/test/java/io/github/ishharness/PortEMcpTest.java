package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.function.Function;
import org.junit.jupiter.api.Test;

/** Ported from IshClientTest.skillCatalogUsesRustSharedOperationsWhenNativeLibraryIsConfigured: the MCP protocol helpers and
 * the host-callback MCP server (Rust dispatches and encodes, the host supplies tool/resource/prompt results). */
class PortEMcpTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static JsonNode call(IshClient ish, String op, Object payload) {
    return ish.invoke(op, MAPPER.valueToTree(payload));
  }

  private static Map<String, Object> m(Object... kv) {
    Map<String, Object> map = new LinkedHashMap<>();
    for (int i = 0; i < kv.length; i += 2) map.put((String) kv[i], kv[i + 1]);
    return map;
  }

  private static JsonNode json(String text) {
    try {
      return MAPPER.readTree(text);
    } catch (Exception error) {
      throw new IllegalArgumentException(error);
    }
  }

  private static JsonNode id7() {
    return MAPPER.getNodeFactory().numberNode(7);
  }

  @Test
  void clientRequestAndCompletionsDifferByModernResultType() {
    try (var ish = IshClient.load()) {
      JsonNode request = call(ish, OpNames.MCP_CLIENT_REQUEST, m("id", 7, "method", "tools/list", "params", Map.of()));
      assertEquals("tools/list", request.path("method").asText());
      JsonNode legacy = call(ish, OpNames.MCP_SERVER_COMPLETE_RESULT, m("id", request.path("id"), "result", Map.of()));
      JsonNode modern = call(ish, OpNames.MCP_SERVER_COMPLETE_RESULT,
          m("id", request.path("id"), "result", Map.of(), "kind", "generic", "modern", true));
      assertFalse(legacy.path("result").has("resultType"));
      assertEquals("complete", modern.path("result").path("resultType").asText());
      assertFalse(call(ish, OpNames.MCP_SERVER_COMPLETE_TOOL, m("id", id7(), "text", "ok")).path("result").has("resultType"));
      assertFalse(call(ish, OpNames.MCP_SERVER_COMPLETE_TOOL, m("id", id7(), "tool_result", json("{\"content\":[]}")))
          .path("result").has("resultType"));
    }
  }

  @Test
  void structuredToolResultsAreValidatedAgainstTheOutputSchema() {
    try (var ish = IshClient.load()) {
      JsonNode schema = json("{\"type\":\"object\",\"properties\":{\"count\":{\"type\":\"integer\"}},\"required\":[\"count\"]}");
      JsonNode valid = json("{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"count\\\":2}\"}],\"structuredContent\":{\"count\":2}}");
      JsonNode invalid = json("{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"count\\\":\\\"two\\\"}\"}],\"structuredContent\":{\"count\":\"two\"}}");
      assertFalse(call(ish, OpNames.MCP_SERVER_COMPLETE_TOOL, m("id", id7(), "tool_result", valid, "output_schema", schema,
          "modern", true, "server_name", "ish-mcp-server", "server_version", "1.0")).path("result").path("isError").asBoolean());
      assertTrue(call(ish, OpNames.MCP_SERVER_COMPLETE_TOOL, m("id", id7(), "tool_result", invalid, "output_schema", schema,
          "modern", true, "server_name", "ish-mcp-server", "server_version", "1.0")).path("result").path("isError").asBoolean());
    }
  }

  @Test
  void catalogPagesCarryNextCursorAndContinuationIsDecidedByRust() {
    try (var ish = IshClient.load()) {
      JsonNode page = call(ish, OpNames.MCP_CLIENT_CATALOG_PAGE,
          m("result", Map.of("tools", List.of(Map.of("name", "lookup")), "nextCursor", "cursor-1"), "kind", "tools"));
      assertEquals("cursor-1", page.path("next_cursor").asText());
      assertTrue(call(ish, OpNames.MCP_CLIENT_CATALOG_CONTINUE,
          m("seen_cursors", List.of(), "pages_returned", 1, "next_cursor", "cursor-1")).path("continue").asBoolean());
    }
  }

  // --- host-callback MCP server: the host loop the old McpServer ran around Rust dispatch ---

  private static final class HostServer {
    final IshClient ish;
    final List<JsonNode> tools;
    final List<JsonNode> resources;
    final List<JsonNode> templates;
    final List<JsonNode> prompts;
    final Map<String, Function<JsonNode, Object>> callbacks = new LinkedHashMap<>();

    HostServer(IshClient ish, List<JsonNode> tools, List<JsonNode> resources, List<JsonNode> templates, List<JsonNode> prompts) {
      this.ish = ish;
      this.tools = tools;
      this.resources = resources;
      this.templates = templates;
      this.prompts = prompts;
    }

    JsonNode handle(String requestJson) {
      JsonNode action = call(ish, OpNames.MCP_SERVER_DISPATCH, m("request", json(requestJson), "tools", tools, "resources", resources,
          "resource_templates", templates, "prompts", prompts, "server_name", "example", "server_version", "2.0.0",
          "instructions", "Use the catalog tool."));
      String name = action.path("action").asText();
      if (name.equals("ignore")) return null;
      if (name.equals("respond")) return action.path("response");
      Function<JsonNode, Object> callback = callbacks.get(action.path("callback_id").asText());
      assertNotNull(callback, "no host callback for " + action.path("callback_id").asText());
      return call(ish, OpNames.MCP_SERVER_COMPLETE_RESULT, m("id", action.path("id"), "result", callback.apply(action),
          "action", action, "callback_error", false, "callback_error_message", "", "server_name", "example", "server_version", "2.0.0"));
    }
  }

  private static JsonNode contentsOf(String uri, String text) {
    return MAPPER.valueToTree(Map.of("contents", List.of(Map.of("uri", uri, "text", text))));
  }

  private static HostServer server(IshClient ish) {
    HostServer server = new HostServer(ish,
        List.of(json("{\"name\":\"increment\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"integer\"}},\"required\":[\"value\"]},"
            + "\"outputSchema\":{\"type\":\"object\",\"properties\":{\"result\":{\"type\":\"integer\"}},\"required\":[\"result\"]}}")),
        List.of(json("{\"uri\":\"file:///guide\",\"name\":\"guide\",\"mimeType\":\"text/plain\"}")),
        List.of(json("{\"uriTemplate\":\"file:///docs/{path}\",\"name\":\"document\",\"mimeType\":\"text/plain\"}")),
        List.of(json("{\"name\":\"review\",\"description\":\"Review a topic\",\"arguments\":[{\"name\":\"topic\",\"required\":true}]}")));
    server.callbacks.put("tool:increment", action -> MAPPER.createObjectNode().put("result", action.path("arguments").path("value").asInt() + 1));
    server.callbacks.put("resource:file:///guide", action -> contentsOf("file:///guide", "Use Rust dispatch."));
    server.callbacks.put("template:file:///docs/{path}", action -> {
      String path = action.path("arguments").path("path").asText();
      return contentsOf("file:///docs/" + path, "Document " + path);
    });
    server.callbacks.put("prompt:review", action -> MAPPER.valueToTree(Map.of("messages", List.of(Map.of("role", "user",
        "content", Map.of("type", "text", "text", "Review " + action.path("arguments").path("topic").asText()))))));
    server.callbacks.put("completion", action -> MAPPER.valueToTree(Map.of("completion", Map.of("values", List.of("catalog")))));
    return server;
  }

  @Test
  void serverToolCallReturnsStructuredContentFromTheHostCallback() {
    try (var ish = IshClient.load()) {
      JsonNode response = server(ish).handle(
          "{\"jsonrpc\":\"2.0\",\"id\":21,\"method\":\"tools/call\",\"params\":{\"name\":\"increment\",\"arguments\":{\"value\":4}}}");
      assertEquals(5, response.path("result").path("structuredContent").path("result").asInt());
    }
  }

  @Test
  void serverResourceTemplatePromptAndCompletionRequestsAreEncodedByRust() {
    try (var ish = IshClient.load()) {
      HostServer server = server(ish);
      assertEquals("Use Rust dispatch.", server.handle(
          "{\"jsonrpc\":\"2.0\",\"id\":22,\"method\":\"resources/read\",\"params\":{\"uri\":\"file:///guide\"}}")
          .path("result").path("contents").get(0).path("text").asText());
      JsonNode prompt = server.handle(
          "{\"jsonrpc\":\"2.0\",\"id\":23,\"method\":\"prompts/get\",\"params\":{\"name\":\"review\",\"arguments\":{\"topic\":\"parity\"}}}");
      assertEquals("Review a topic", prompt.path("result").path("description").asText());
      assertEquals("Review parity", prompt.path("result").path("messages").get(0).path("content").path("text").asText());
      assertEquals("Document start", server.handle(
          "{\"jsonrpc\":\"2.0\",\"id\":24,\"method\":\"resources/read\",\"params\":{\"uri\":\"file:///docs/start\"}}")
          .path("result").path("contents").get(0).path("text").asText());
      assertEquals("catalog", server.handle(
          "{\"jsonrpc\":\"2.0\",\"id\":25,\"method\":\"completion/complete\",\"params\":{\"ref\":{\"type\":\"ref/prompt\",\"name\":\"review\"},"
              + "\"argument\":{\"name\":\"topic\",\"value\":\"par\"}}}")
          .path("result").path("completion").path("values").get(0).asText());
    }
  }

  @Test
  void binaryResourceBytesAreBase64EncodedByRust() {
    try (var ish = IshClient.load()) {
      HostServer server = new HostServer(ish, List.of(),
          List.of(json("{\"uri\":\"file://binary\",\"name\":\"binary\",\"mimeType\":\"application/octet-stream\"}")), List.of(), List.of());
      server.callbacks.put("resource:file://binary", action -> {
        ObjectNode result = MAPPER.createObjectNode();
        var bytes = result.putArray("bytes");
        for (int value : new int[] {0, 127, 255, 10}) bytes.add(value);
        result.put("mime_type", "application/octet-stream");
        return result;
      });
      assertEquals("AH//Cg==", server.handle(
          "{\"jsonrpc\":\"2.0\",\"id\":26,\"method\":\"resources/read\",\"params\":{\"uri\":\"file://binary\"}}")
          .path("result").path("contents").get(0).path("blob").asText());
    }
  }

  @Test
  void serverListsToolsForALineOfStdioInput() {
    try (var ish = IshClient.load()) {
      // One line of the stdio protocol: the host reads a line, Rust dispatches it, the host writes the response.
      JsonNode response = server(ish).handle("{\"jsonrpc\":\"2.0\",\"id\":26,\"method\":\"tools/list\"}");
      assertEquals("increment", response.path("result").path("tools").get(0).path("name").asText());
    }
  }
}
