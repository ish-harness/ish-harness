package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.nio.file.Path;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Ported from IshClientTest.mcpTransportClientRunsRustOwnedStdioLifecycleWhenNativeLibraryIsConfigured and
 * IshClientTest.mcpTransportTimeoutDefaultsAndExplicitOverridesAreAppliedByRust. Rust owns the stdio child process; the
 * peer is this class's own main method (the old McpStdioTestServer). */
class PortEMcpTransportTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static JsonNode call(IshClient ish, String op, Object payload) {
    return ish.invoke(op, MAPPER.valueToTree(payload));
  }

  private static Map<String, Object> m(Object... kv) {
    Map<String, Object> map = new LinkedHashMap<>();
    for (int i = 0; i < kv.length; i += 2) map.put((String) kv[i], kv[i + 1]);
    return map;
  }

  /** Minimal line-oriented MCP peer. An optional first argument delays every response by that many milliseconds. */
  public static final class Peer {
    public static void main(String[] args) throws Exception {
      long delayMillis = args.length == 0 ? 0 : Long.parseLong(args[0]);
      try (var input = new BufferedReader(new InputStreamReader(System.in))) {
        String line;
        while ((line = input.readLine()) != null) {
          JsonNode request = MAPPER.readTree(line);
          if (!request.has("id")) continue;
          if (delayMillis > 0) Thread.sleep(delayMillis);
          ObjectNode result = MAPPER.createObjectNode();
          switch (request.path("method").asText()) {
            case "server/discover" -> result.putArray("supportedVersions").add("2026-07-28");
            case "tools/list" -> result.putArray("tools").addObject().put("name", "echo").put("description", "Echo input");
            case "tools/call" -> result.putArray("content").addObject().put("type", "text").put("text", "shared transport works");
            default -> {}
          }
          ObjectNode response = MAPPER.createObjectNode().put("jsonrpc", "2.0");
          response.set("id", request.get("id"));
          response.set("result", result);
          System.out.println(MAPPER.writeValueAsString(response));
          System.out.flush();
        }
      }
    }
  }

  static List<String> peerCommand(String... extra) {
    String javaName = System.getProperty("os.name", "").toLowerCase().contains("win") ? "java.exe" : "java";
    Path java = Path.of(System.getProperty("java.home"), "bin", javaName);
    List<String> command = new java.util.ArrayList<>(List.of(java.toString(), "-cp", System.getProperty("java.class.path"), Peer.class.getName()));
    command.addAll(List.of(extra));
    return command;
  }

  @Test
  void stdioTransportRunsRustOwnedLifecycleAndRejectsClosedHandles() {
    try (var ish = IshClient.load()) {
      String handle = call(ish, OpNames.MCP_TRANSPORT_START_STDIO, m("command", peerCommand())).path("handle").asText();
      assertFalse(handle.isEmpty());
      assertEquals("echo", call(ish, OpNames.MCP_TRANSPORT_CALL, m("handle", handle, "action", "list_tools", "params", Map.of()))
          .path("tools").get(0).path("name").asText());
      assertEquals("shared transport works", call(ish, OpNames.MCP_TRANSPORT_CALL,
          m("handle", handle, "action", "call_tool", "params", Map.of("name", "echo", "arguments", Map.of("value", 7)))).path("text").asText());
      call(ish, OpNames.MCP_TRANSPORT_NOTIFY, m("handle", handle, "method", "notifications/initialized"));
      call(ish, OpNames.MCP_TRANSPORT_CLOSE, m("handle", handle));
      IshException closed = assertThrows(IshException.class,
          () -> call(ish, OpNames.MCP_TRANSPORT_CALL, m("handle", handle, "action", "list_tools", "params", Map.of())));
      assertTrue(closed.getMessage().contains("Invalid MCP client handle"), closed.getMessage());
    }
  }

  @Test
  void transportTimeoutDefaultsAndExplicitOverridesAreAppliedByRust() {
    List<String> delayedPeer = peerCommand("100");
    try (var ish = IshClient.load()) {
      Map<String, Object> defaults = m("command", delayedPeer);
      defaults.put("timeout", null);
      String handle = call(ish, OpNames.MCP_TRANSPORT_START_STDIO, defaults).path("handle").asText();
      try {
        assertEquals("echo", call(ish, OpNames.MCP_TRANSPORT_CALL, m("handle", handle, "action", "list_tools", "params", Map.of()))
            .path("tools").get(0).path("name").asText());
      } finally {
        call(ish, OpNames.MCP_TRANSPORT_CLOSE, m("handle", handle));
      }
    }
    try (var ish = IshClient.load()) {
      IshException timeout = assertThrows(IshException.class, () -> {
        String handle = call(ish, OpNames.MCP_TRANSPORT_START_STDIO, m("command", delayedPeer, "timeout", 0.01)).path("handle").asText();
        try {
          call(ish, OpNames.MCP_TRANSPORT_CALL, m("handle", handle, "action", "list_tools", "params", Map.of()));
        } finally {
          call(ish, OpNames.MCP_TRANSPORT_CLOSE, m("handle", handle));
        }
      });
      assertTrue(timeout.getMessage().toLowerCase().contains("timed out"), timeout.getMessage());
    }
  }
}
