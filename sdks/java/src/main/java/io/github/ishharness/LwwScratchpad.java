package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.Map;
import java.util.Objects;

/** Last-write-wins shared scratchpad backed by Rust. */
public final class LwwScratchpad implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  public LwwScratchpad(IshClient client) {
    this.client = Objects.requireNonNull(client, "client");
    this.handle = invoke("scratchpad.create", Map.of()).path("handle").asText();
    if (handle.isBlank())
      throw new IshClient.IshException("Rust did not return a scratchpad handle");
  }

  public LwwScratchpad(IshClient client, String nodeId) {
    this.client = Objects.requireNonNull(client, "client");
    this.handle = invoke("scratchpad.create", Map.of("node_id", nodeId)).path("handle").asText();
    if (handle.isBlank())
      throw new IshClient.IshException("Rust did not return a scratchpad handle");
  }

  public void set(String key, Object value, double timestamp) {
    invoke(
        "scratchpad.set",
        Map.of("handle", handle, "key", key, "value", value, "timestamp", timestamp));
  }

  public void set(String key, Object value) {
    invoke("scratchpad.set", Map.of("handle", handle, "key", key, "value", value));
  }

  public JsonNode get(String key) {
    JsonNode value = invoke("scratchpad.get", Map.of("handle", handle, "key", key)).get("value");
    return value == null || value.isNull() ? null : value;
  }

  public JsonNode export() {
    return invoke("scratchpad.export", Map.of("handle", handle));
  }

  public int merge(Map<String, ?> entries) {
    return invoke("scratchpad.merge", Map.of("handle", handle, "entries", entries))
        .path("merged")
        .asInt();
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


}
