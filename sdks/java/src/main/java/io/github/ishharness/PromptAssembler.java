package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.List;
import java.util.Objects;

/** Assembles model instructions using the shared Rust prompt policy. */
public final class PromptAssembler {
  private static final ObjectMapper JSON = new ObjectMapper();

  public record Subagent(String name, String description) {}

  public record ContextProjection(String key, String value) {}

  private final IshClient client;

  public PromptAssembler(IshClient client) {
    this.client = Objects.requireNonNull(client, "client");
  }

  public String assemble(
      String baseInstructions,
      List<Subagent> subagents,
      List<ContextProjection> contextProjections,
      String contextBlock) {
    var request = JSON.createObjectNode();
    request.put("base_instructions", baseInstructions == null ? "" : baseInstructions);
    request.set("subagents", JSON.valueToTree(subagents == null ? List.of() : subagents));
    request.set(
        "context_projections",
        JSON.valueToTree(contextProjections == null ? List.of() : contextProjections));
    if (contextBlock == null) request.putNull("context_block");
    else request.put("context_block", contextBlock);
    JsonNode result = client.invoke("prompt.assemble", request);
    return result.path("prompt").asText();
  }

  public String assemble(String baseInstructions) {
    return assemble(baseInstructions, List.of(), List.of(), null);
  }
}
