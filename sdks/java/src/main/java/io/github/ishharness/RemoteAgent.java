package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Map;
import java.util.Objects;

/** Calls a remote ISh endpoint through Rust's shared HTTP client. */
public final class RemoteAgent {
  private final IshClient client; private final String url, name, apiKey; private final double timeout;
  public RemoteAgent(IshClient client, String url) { this(client, url, "remote_agent", null, 60); }
  public RemoteAgent(IshClient client, String url, String name, String apiKey, double timeout) {
    this.client = Objects.requireNonNull(client, "client"); this.url = url; this.name = name; this.apiKey = apiKey; this.timeout = timeout;
  }
  public JsonNode run(String prompt) { return client.invoke("remote_agent.run", new com.fasterxml.jackson.databind.ObjectMapper().valueToTree(Map.of("url", url, "prompt", prompt, "api_key", apiKey == null ? "" : apiKey, "timeout", timeout))).path("result"); }
  public String call(String task) { return run(task).path("content").asText(); }
}
