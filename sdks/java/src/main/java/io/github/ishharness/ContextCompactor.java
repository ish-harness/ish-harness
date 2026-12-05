package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Uses Rust's shared implementation for bounded conversation history compaction. */
public final class ContextCompactor {
  private static final ObjectMapper JSON = new ObjectMapper();

  private ContextCompactor() {}

  public static List<JsonNode> compact(
      IshClient client,
      List<? extends JsonNode> messages,
      int maxMessages,
      int keepFirst,
      int keepLast) {
    Objects.requireNonNull(client, "client");
    Objects.requireNonNull(messages, "messages");
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("messages", messages);
    payload.put("max_messages", maxMessages);
    payload.put("keep_first", keepFirst);
    payload.put("keep_last", keepLast);
    List<JsonNode> result = new java.util.ArrayList<>();
    client
        .invoke("context.compact_messages", JSON.valueToTree(payload))
        .forEach(item -> result.add(item.deepCopy()));
    return List.copyOf(result);
  }

  public static List<JsonNode> compact(IshClient client, List<? extends JsonNode> messages) {
    Objects.requireNonNull(client, "client");
    Objects.requireNonNull(messages, "messages");
    Map<String, Object> payload = new LinkedHashMap<>();
    payload.put("messages", messages);
    List<JsonNode> result = new java.util.ArrayList<>();
    client
        .invoke("context.compact_messages", JSON.valueToTree(payload))
        .forEach(item -> result.add(item.deepCopy()));
    return List.copyOf(result);
  }
}
