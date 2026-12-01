package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.List;
import java.util.Objects;

/** Convenience adapter exposing the shared Rust progressive Blackboard tool. */
public final class ProgressiveContext {
  private final ContextStore context;
  private final String defaultKey;

  public ProgressiveContext(ContextStore context) {
    this(context, null);
  }

  public ProgressiveContext(ContextStore context, String defaultKey) {
    this.context = Objects.requireNonNull(context, "context");
    this.defaultKey = defaultKey;
  }

  /** Return only the Rust-defined Blackboard tool, matching Python ProgressiveContext.get_tools. */
  public List<JsonNode> getTools(String agentName) {
    return context.agentTools(agentName, defaultKey, true);
  }

  public List<JsonNode> getTools() {
    return getTools("agent");
  }
}
