package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.List;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Objects;

/** Rust-backed command and keyword guardrail checker. */
public final class GuardrailChecker implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  public GuardrailChecker(IshClient client) {
    this(client, null, null);
  }

  public GuardrailChecker(
      IshClient client, List<String> deniedCommands, List<String> blockedKeywords) {
    this.client = Objects.requireNonNull(client, "client");
    Map<String, Object> request = new LinkedHashMap<>();
    if (deniedCommands != null) request.put("denied_commands", deniedCommands);
    if (blockedKeywords != null) request.put("blocked_keywords", blockedKeywords);
    this.handle =
        invoke("guardrail.create", request)
            .path("handle")
            .asText();
  }

  public JsonNode check(String payload) {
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


}
