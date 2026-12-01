package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Objects;
import java.util.function.Consumer;
import java.util.function.Function;

/** Reusable thin agent wrapper over IshClient run and stream methods. */
public final class Agent implements AutoCloseable {
  private final IshClient client; private final String model, systemPrompt;
  private final Function<String, IshClient.AgentRequest> requestFactory;
  private boolean closed;
  public Agent(IshClient client) { this(client, null, ""); }
  public Agent(IshClient client, String model, String systemPrompt) {
    this.client = Objects.requireNonNull(client, "client"); this.model = model; this.systemPrompt = systemPrompt == null ? "" : systemPrompt;
    this.requestFactory = prompt -> {
      IshClient.AgentRequest request = new IshClient.AgentRequest(prompt);
      if (!this.systemPrompt.isEmpty()) request.systemPrompt(this.systemPrompt);
      if (this.model != null) request.model(this.model);
      return request;
    };
  }
  /** Uses a request factory to keep arbitrary SDK configuration and host callbacks available. */
  public Agent(IshClient client, Function<String, IshClient.AgentRequest> requestFactory) {
    this.client = Objects.requireNonNull(client, "client"); this.requestFactory = Objects.requireNonNull(requestFactory, "requestFactory");
    this.model = null; this.systemPrompt = "";
  }
  public JsonNode run(String prompt) { try (IshClient.AgentRequest request = requestFactory.apply(prompt)) { return client.runAgent(request); } }
  public JsonNode stream(String prompt, Consumer<JsonNode> onEvent) { try (IshClient.AgentRequest request = requestFactory.apply(prompt)) { return client.streamAgent(request, onEvent); } }
  @Override public void close() {
    if (closed) return;
    closed = true;
  }
}
