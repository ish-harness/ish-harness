package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.BufferedReader;
import java.io.InputStreamReader;

/** Minimal line-oriented MCP peer used by the Java transport integration test. */
public final class McpStdioTestServer {
  private static final ObjectMapper JSON = new ObjectMapper();

  private McpStdioTestServer() {}

  public static void main(String[] args) throws Exception {
    long delayMillis = args.length == 0 ? 0 : Long.parseLong(args[0]);
    try (var input = new BufferedReader(new InputStreamReader(System.in))) {
      String line;
      while ((line = input.readLine()) != null) {
        JsonNode request = JSON.readTree(line);
        if (!request.has("id")) continue;
        if (delayMillis > 0) Thread.sleep(delayMillis);
        ObjectNode result = JSON.createObjectNode();
        switch (request.path("method").asText()) {
          case "server/discover" -> result.putArray("supportedVersions").add("2026-07-28");
          case "tools/list" ->
              result
                  .putArray("tools")
                  .addObject()
                  .put("name", "echo")
                  .put("description", "Echo input");
          case "tools/call" ->
              result
                  .putArray("content")
                  .addObject()
                  .put("type", "text")
                  .put("text", "shared transport works");
          default -> {}
        }
        ObjectNode response = JSON.createObjectNode().put("jsonrpc", "2.0");
        response.set("id", request.get("id"));
        response.set("result", result);
        System.out.println(JSON.writeValueAsString(response));
        System.out.flush();
      }
    }
  }
}
