package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.Map;
import java.util.Objects;

/** Rust-backed metrics accumulator shared with Python's MetricsInterceptor. */
public final class Metrics implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  public Metrics(IshClient client) {
    this.client = Objects.requireNonNull(client, "client");
    this.handle = client.invoke("metrics.create", JSON.createObjectNode()).path("handle").asText();
  }

  public void recordCall(String entityType, Double durationMs) {
    ensureOpen();
    Map<String, Object> payload = new java.util.LinkedHashMap<>();
    payload.put("handle", handle);
    payload.put("entity_type", entityType);
    payload.put("duration_ms", durationMs);
    invoke("metrics.record_call", payload);
  }

  public void recordCall(String entityType) {
    recordCall(entityType, null);
  }

  public void recordError() {
    ensureOpen();
    invoke("metrics.record_error", Map.of("handle", handle));
  }

  public void onLifecycle(JsonNode request) {
    ensureOpen();
    invoke("metrics.on_lifecycle", Map.of("handle", handle, "request", request));
  }

  public JsonNode snapshot() {
    ensureOpen();
    return invoke("metrics.snapshot", Map.of("handle", handle));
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
    if (closed) throw new IllegalStateException("Metrics is closed");
  }
}
