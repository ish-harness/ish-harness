package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Rust-backed task plan state and Markdown rendering. */
public final class Plan implements AutoCloseable {
  public record PlanStep(String id, String title, String status, String notes) {}

  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  public Plan(IshClient client) {
    this.client = Objects.requireNonNull(client, "client");
    this.handle = client.invoke("plan.create", JSON.createObjectNode()).path("handle").asText();
  }

  public String update(List<? extends JsonNode> steps) {
    ensureOpen();
    return invoke("plan.update", Map.of("handle", handle, "steps", steps))
        .path("markdown")
        .asText();
  }

  public List<PlanStep> steps() {
    ensureOpen();
    List<PlanStep> steps = new java.util.ArrayList<>();
    invoke("plan.steps", Map.of("handle", handle))
        .path("steps")
        .forEach(
            step ->
                steps.add(
                    new PlanStep(
                        step.path("id").asText(),
                        step.path("title").asText(),
                        step.path("status").asText("pending"),
                        step.path("notes").isNull() ? null : step.path("notes").asText())));
    return List.copyOf(steps);
  }

  public String toMarkdown() {
    ensureOpen();
    return invoke("plan.markdown", Map.of("handle", handle)).path("markdown").asText();
  }

  /** Returns the Rust-defined update-plan tool descriptor for an AgentRequest. */
  public List<JsonNode> agentTools() {
    ensureOpen();
    List<JsonNode> tools = new java.util.ArrayList<>();
    invoke("plan.markdown", Map.of("handle", handle))
        .path("tools")
        .forEach(tool -> tools.add(tool.deepCopy()));
    return List.copyOf(tools);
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
    if (closed) throw new IllegalStateException("Plan is closed");
  }
}
