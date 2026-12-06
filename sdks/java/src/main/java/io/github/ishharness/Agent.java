package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Objects;
import java.util.function.Consumer;

/** Thin reusable facade over Rust request planning and agent execution. */
public final class Agent implements AutoCloseable {
  private final IshClient client;
  private final IshClient.AgentRequest request;

  public Agent(IshClient client, IshClient.AgentRequest request) {
    this.client = Objects.requireNonNull(client, "client");
    this.request = Objects.requireNonNull(request, "request");
  }

  public JsonNode run() {
    return client.runAgent(request);
  }

  public JsonNode run(String prompt) {
    return client.runAgent(request.userPrompt(Objects.requireNonNull(prompt, "prompt")));
  }

  public JsonNode stream(Consumer<JsonNode> onEvent) {
    return client.streamAgent(request, Objects.requireNonNull(onEvent, "onEvent"));
  }

  public JsonNode stream(String prompt, Consumer<JsonNode> onEvent) {
    return client.streamAgent(request.userPrompt(Objects.requireNonNull(prompt, "prompt")),
        Objects.requireNonNull(onEvent, "onEvent"));
  }

  @Override public void close() {}
}
