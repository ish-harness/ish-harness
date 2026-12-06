package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Web-fetch helpers backed by the shared Rust runtime. */
public final class WebTools {
  private static final ObjectMapper JSON = new ObjectMapper();

  private WebTools() {}

  public static String fetchPage(IshClient client, String url) {
    Objects.requireNonNull(client, "client");
    return client
        .invoke("web.fetch_page", JSON.valueToTree(Map.of("url", url)))
        .path("output")
        .asText();
  }

  public static String fetchPage(IshClient client, String url, int maxChars) {
    return fetchPage(client, url, maxChars, null, null, null, null);
  }

  public static String fetchPage(
      IshClient client,
      String url,
      int maxChars,
      Double timeoutSeconds,
      Integer maxRedirects,
      String userAgent,
      Long maxResponseBytes) {
    Objects.requireNonNull(client, "client");
    Map<String, Object> payload = new java.util.LinkedHashMap<>();
    payload.put("url", url);
    payload.put("max_chars", maxChars);
    if (timeoutSeconds != null) payload.put("timeout_seconds", timeoutSeconds);
    if (maxRedirects != null) payload.put("max_redirects", maxRedirects);
    if (userAgent != null) payload.put("user_agent", userAgent);
    if (maxResponseBytes != null) payload.put("max_response_bytes", maxResponseBytes);
    return client.invoke("web.fetch_page", JSON.valueToTree(payload)).path("output").asText();
  }

  /** Returns Rust-generated operation descriptors suitable for AgentRequest.operationTool. */
  public static List<JsonNode> agentTools(IshClient client) {
    Objects.requireNonNull(client, "client");
    JsonNode descriptors = client.invoke("web.tools", JSON.createObjectNode()).path("tools");
    ArrayList<JsonNode> tools = new ArrayList<>();
    for (JsonNode descriptor : descriptors) tools.add(descriptor.deepCopy());
    return List.copyOf(tools);
  }
}
