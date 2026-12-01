package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Rust-owned filesystem permission manager. */
public final class PermissionsManager implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();

  public record Rule(List<String> paths, List<String> operations, String mode) {
    public Rule(List<String> paths) {
      this(paths, null, null);
    }
  }

  private final IshClient client;
  private final String handle;
  private boolean closed;

  public PermissionsManager(IshClient client, List<Rule> rules, String defaultMode) {
    this.client = Objects.requireNonNull(client, "client");
    ObjectNode payload = JSON.createObjectNode();
    payload.set("rules", JSON.valueToTree(rules));
    if (defaultMode != null && !defaultMode.isBlank()) payload.put("default_mode", defaultMode);
    this.handle = invoke("permissions.create", payload).path("handle").asText();
  }

  public PermissionsManager(IshClient client) {
    this(client, List.of(), null);
  }

  public JsonNode explain(String operation, String path) {
    ensureOpen();
    return invoke(
        "permissions.check", Map.of("handle", handle, "operation", operation, "path", path));
  }

  public boolean check(String operation, String path) {
    return explain(operation, path).path("allowed").asBoolean();
  }

  public Boolean checkFileTool(String toolName, String path) {
    ensureOpen();
    JsonNode allowed = invoke("permissions.check_file_tool", Map.of(
        "handle", handle, "tool_name", toolName, "path", path)).get("allowed");
    return allowed == null || allowed.isNull() ? null : allowed.asBoolean();
  }

  public JsonNode explainFileTool(String toolName, String path) {
    ensureOpen();
    JsonNode decision = invoke("permissions.explain_file_tool", Map.of(
        "handle", handle, "tool_name", toolName, "path", path)).get("decision");
    return decision == null || decision.isNull() ? null : decision.deepCopy();
  }
  public JsonNode checkToolCall(String toolName, JsonNode inputPayload) {
    ensureOpen(); ObjectNode request = JSON.createObjectNode().put("handle", handle).put("tool_name", toolName);
    request.set("input_payload", inputPayload); return invoke("permissions.check_tool_call", request);
  }

  @Override
  public void close() {
    if (closed) return;
    invoke("permissions.remove", Map.of("handle", handle));
    closed = true;
  }

  private JsonNode invoke(String operation, Object payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("PermissionsManager is closed");
  }
}
