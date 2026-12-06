package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Objects;
import java.util.Optional;

/** Offloads oversized tool output with the shared Rust artifact routine. */
public final class ContextOffloader {
  private static final ObjectMapper JSON = new ObjectMapper();

  private ContextOffloader() {}

  public static Optional<String> offload(
      IshClient client,
      String output,
      int maxBytes,
      String directory,
      String entityName,
      String spanId,
      int previewChars) {
    Objects.requireNonNull(client, "client");
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("output", output);
    payload.put("max_bytes", maxBytes);
    payload.put("directory", directory);
    payload.put("entity_name", entityName);
    payload.put("span_id", spanId);
    payload.put("preview_chars", previewChars);
    JsonNode result =
        client.invoke("context.offload_output", JSON.valueToTree(payload)).path("offloaded");
    return result.isNull() ? Optional.empty() : Optional.of(result.asText());
  }

  public static Optional<String> offload(IshClient client, String output) {
    Objects.requireNonNull(client, "client");
    JsonNode result = client.invoke("context.offload_output", JSON.valueToTree(Map.of("output", output))).path("offloaded");
    return result.isNull() ? Optional.empty() : Optional.of(result.asText());
  }
}
