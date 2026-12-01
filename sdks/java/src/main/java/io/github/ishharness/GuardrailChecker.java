package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Rust-backed command and keyword guardrail checker. */
public final class GuardrailChecker implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  public GuardrailChecker(IshClient client) {
    this(client, List.of(), List.of());
  }

  public GuardrailChecker(
      IshClient client, List<String> deniedCommands, List<String> blockedKeywords) {
    this.client = Objects.requireNonNull(client, "client");
    this.handle =
        invoke(
                "guardrail.create",
                Map.of("denied_commands", deniedCommands, "blocked_keywords", blockedKeywords))
            .path("handle")
            .asText();
  }

  public JsonNode check(String payload) {
    ensureOpen();
    JsonNode violation =
        invoke("guardrail.check", Map.of("handle", handle, "payload", payload)).get("violation");
    return violation == null || violation.isNull() ? null : violation.deepCopy();
  }

  @Override
  public void close() {
    if (closed) return;
    invoke("handle.close", Map.of("handle", handle));
    closed = true;
  }

  private JsonNode invoke(String operation, Map<String, ?> values) {
    return client.invoke(operation, JSON.valueToTree(values));
  }

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("GuardrailChecker is closed");
  }
}
