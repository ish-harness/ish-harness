package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.Objects;

/** Inspect and explicitly reconcile durable Rust runner checkpoints. */
public final class RunnerCheckpointStore implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  public RunnerCheckpointStore(IshClient client, String databasePath) {
    this.client = Objects.requireNonNull(client, "client");
    if (databasePath == null || databasePath.isBlank())
      throw new IllegalArgumentException("databasePath must not be blank");
    ObjectNode request = JSON.createObjectNode().put("path", databasePath).put("mode", "DiskSync");
    this.handle = client.invoke("persistence.create", request).path("handle").asText();
  }

  public String handle() {
    return handle;
  }

  public JsonNode get(String runId) {
    ensureOpen();
    JsonNode checkpoint =
        client
            .invoke(
                "runner.checkpoint.get",
                JSON.createObjectNode().put("handle", handle).put("run_id", runId))
            .get("checkpoint");
    return checkpoint == null || checkpoint.isNull() ? null : checkpoint.deepCopy();
  }

  public JsonNode reconcile(String runId, long expectedRevision, long sequence, JsonNode state) {
    ensureOpen();
    ObjectNode request =
        JSON.createObjectNode()
            .put("handle", handle)
            .put("run_id", runId)
            .put("expected_revision", expectedRevision)
            .put("sequence", sequence);
    request.set("state", Objects.requireNonNull(state, "state"));
    return client.invoke("runner.checkpoint.reconcile", request).path("checkpoint").deepCopy();
  }

  public void flush() {
    ensureOpen();
    client.invoke("persistence.flush", JSON.createObjectNode().put("handle", handle));
  }

  @Override
  public void close() {
    if (closed) return;
    client.invoke("handle.close", JSON.createObjectNode().put("handle", handle));
    closed = true;
  }

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("RunnerCheckpointStore is closed");
  }
}
