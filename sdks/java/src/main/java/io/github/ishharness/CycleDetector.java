package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Rust-backed detection of repeated tool/payload pairs. */
public final class CycleDetector implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  public CycleDetector(IshClient client) {
    this(client, Map.of());
  }

  public CycleDetector(IshClient client, int maxRepeatedCalls, int windowSize) {
    this(client, Map.of("max_repeated_calls", maxRepeatedCalls, "window_size", windowSize));
  }

  private CycleDetector(IshClient client, Map<String, ?> options) {
    this.client = Objects.requireNonNull(client, "client");
    this.handle = invoke("cycle_detector.create", options).path("handle").asText();
  }

  public JsonNode record(String toolName, String payloadHash) {
    ensureOpen();
    return invoke(
        "cycle_detector.record",
        Map.of("handle", handle, "tool_name", toolName, "payload_hash", payloadHash));
  }

  public JsonNode recordEvent(String toolName, Object payload) {
    ensureOpen();
    try {
      return invoke(
          "cycle_detector.record_event",
          Map.of(
              "handle",
              handle,
              "tool_name",
              toolName,
              "payload_json",
              JSON.writeValueAsString(payload)));
    } catch (java.io.IOException error) {
      throw new IshClient.IshException("Could not encode cycle detector payload", error);
    }
  }
  public JsonNode beforeTool(String toolName, Object payload) {
    return beforeTool(toolName, payload, null);
  }

  public JsonNode beforeTool(String toolName, Object payload, String action) {
    ensureOpen();
    Map<String, Object> request = new java.util.HashMap<>();
    request.put("handle", handle);
    request.put("tool_name", toolName);
    request.put("payload", payload);
    if (action != null) request.put("action", action);
    return invoke("cycle_detector.before_tool", request);
  }

  public List<JsonNode> history() {
    ensureOpen();
    List<JsonNode> result = new java.util.ArrayList<>();
    invoke("cycle_detector.history", Map.of("handle", handle))
        .path("cycles")
        .forEach(item -> result.add(item.deepCopy()));
    return List.copyOf(result);
  }

  @Override
  public void close() {
    if (closed) return;
    invoke("handle.close", Map.of("handle", handle));
    closed = true;
  }

  private JsonNode invoke(String operation, Map<String, ?> payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("CycleDetector is closed");
  }
}
