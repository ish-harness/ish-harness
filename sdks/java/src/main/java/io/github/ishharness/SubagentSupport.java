package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Rust-backed task schema, normalization, and context scoping for subagent adapters. */
public final class SubagentSupport {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;

  public SubagentSupport(IshClient client) {
    this.client = Objects.requireNonNull(client, "client");
  }

  public JsonNode taskSchema(Map<String, String> subagents) {
    return client
        .invoke("subagent.task.schema", object("subagents", JSON.valueToTree(subagents)))
        .path("parameters");
  }

  public JsonNode normalizeTask(JsonNode arguments) {
    return client.invoke("subagent.task.normalize", object("arguments", arguments));
  }

  public JsonNode checkRecursion(
      String targetAgent, long depth, List<String> chain, long maxDepth) {
    return client.invoke(
        "subagent.guard.check",
        object(
            "target_agent", JSON.valueToTree(targetAgent),
            "depth", JSON.valueToTree(depth),
            "chain", JSON.valueToTree(chain),
            "max_depth", JSON.valueToTree(maxDepth)));
  }

  public TaskPreparation prepareTask(
      String prompt,
      Map<String, String> sourceData,
      boolean passByReference,
      String subagentInstructions) {
    ArrayNode sources = JSON.createArrayNode();
    sourceData.forEach(
        (key, value) ->
            sources.add(object("key", JSON.valueToTree(key), "value", JSON.valueToTree(value))));
    ObjectNode request =
        object(
            "prompt",
            JSON.valueToTree(prompt),
            "source_data",
            sources,
            "pass_by_reference",
            JSON.valueToTree(passByReference),
            "subagent_instructions",
            JSON.valueToTree(subagentInstructions));
    JsonNode result = client.invoke("subagent.task.prepare", request);
    java.util.ArrayList<String> keys = new java.util.ArrayList<>();
    result.path("context_keys").forEach(key -> keys.add(key.asText()));
    return new TaskPreparation(
        result.path("prompt").asText(prompt), result.path("source_data"), List.copyOf(keys));
  }

  private static ObjectNode object(Object... fields) {
    ObjectNode value = JSON.createObjectNode();
    for (int i = 0; i < fields.length; i += 2)
      value.set((String) fields[i], (JsonNode) fields[i + 1]);
    return value;
  }

  public record TaskPreparation(String prompt, JsonNode sourceData, List<String> contextKeys) {}
}
