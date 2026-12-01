package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.Map;
import java.util.Objects;

/** Typed access to Rust's provider-neutral model decision operation. */
public final class DecisionsClient {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final ObjectNode defaults;
  public DecisionsClient(IshClient client) { this(client, "openai", "gpt-4o-mini", null, null); }
  public DecisionsClient(IshClient client, String provider, String model, String baseUrl, String apiKey) {
    this.client = Objects.requireNonNull(client, "client"); defaults = JSON.createObjectNode().put("provider", provider).put("model", model);
    if (baseUrl != null) defaults.put("base_url", baseUrl); if (apiKey != null) defaults.put("api_key", apiKey);
  }
  public JsonNode decide(String input, JsonNode questions, JsonNode options) {
    ObjectNode payload = JSON.createObjectNode();
    defaults.fields().forEachRemaining(entry -> {
      if (!(entry.getKey().equals("provider") && entry.getValue().asText().equals("openai"))
          && !(entry.getKey().equals("model") && entry.getValue().asText().equals("gpt-4o-mini"))) {
        payload.set(entry.getKey(), entry.getValue().deepCopy());
      }
    });
    payload.put("input", input); payload.set("questions", questions);
    if (options != null && options.isObject()) options.fields().forEachRemaining(entry -> payload.set(entry.getKey(), entry.getValue().deepCopy()));
    return client.invoke("model.decide", payload);
  }
  public JsonNode decide(String input, JsonNode questions) { return decide(input, questions, null); }
}
