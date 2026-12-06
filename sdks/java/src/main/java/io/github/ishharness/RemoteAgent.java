package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Map;
import java.util.Objects;

/** Calls a remote ISh endpoint through Rust's shared HTTP client. */
public final class RemoteAgent {
  private final IshClient client;
  private final String url;
  private final String apiKey;
  private final Double timeout;

  public RemoteAgent(IshClient client, String url) { this(client, url, null, null); }

  public RemoteAgent(IshClient client, String url, String apiKey, Double timeout) {
    this.client = Objects.requireNonNull(client, "client");
    this.url = url;
    this.apiKey = apiKey;
    this.timeout = timeout;
  }
  public JsonNode run(String prompt) {
    Map<String, Object> request = new java.util.LinkedHashMap<>();
    request.put("url", url);
    request.put("prompt", prompt);
    if (apiKey != null) request.put("api_key", apiKey);
    if (timeout != null) request.put("timeout", timeout);
    return client.invoke("remote_agent.run", new com.fasterxml.jackson.databind.ObjectMapper().valueToTree(request)).path("result");
  }
}
